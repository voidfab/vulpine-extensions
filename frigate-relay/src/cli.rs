//! The command line (argparse's tables) and `main`.

use super::*;
use vulpine_helper_support::best_effort;

pub(crate) const fn store(
    names: &'static [&'static str],
    dest: &'static str,
    required: bool,
) -> Opt {
    Opt {
        names,
        kind: Kind::Store,
        dest,
        required,
    }
}

const ENV_FILE: Opt = store(&["--env-file"], "env_file", false);
const URL: Opt = store(&["--url"], "url", false);

static RUN: Parser = Parser {
    prog: "vulpine-frigate-relay run",
    usage: help::RUN_USAGE,
    help: help::RUN_HELP,
    opts: &[
        ENV_FILE,
        URL,
        store(&["--mqtt-env"], "mqtt_env", false),
        store(&["--topic-prefix"], "topic_prefix", false),
    ],
    commands: &[],
};
static PROBE: Parser = Parser {
    prog: "vulpine-frigate-relay probe",
    usage: help::PROBE_USAGE,
    help: help::PROBE_HELP,
    opts: &[ENV_FILE, URL],
    commands: &[],
};
static CHECK: Parser = Parser {
    prog: "vulpine-frigate-relay check",
    usage: help::CHECK_USAGE,
    help: help::CHECK_HELP,
    opts: &[ENV_FILE, URL],
    commands: &[],
};
static ENV_FILE_CMD: Parser = Parser {
    prog: "vulpine-frigate-relay env-file",
    usage: help::ENV_FILE_USAGE,
    help: help::ENV_FILE_HELP,
    opts: &[ENV_FILE],
    commands: &[],
};
static NEW_SECRET: Parser = Parser {
    prog: "vulpine-frigate-relay new-secret",
    usage: help::NEW_SECRET_USAGE,
    help: help::NEW_SECRET_HELP,
    opts: &[store(&["--env-file"], "env_file", true)],
    commands: &[],
};
static TOP: Parser = Parser {
    prog: "vulpine-frigate-relay",
    usage: help::TOP_USAGE,
    help: help::TOP_HELP,
    opts: &[],
    commands: &[
        ("run", &RUN),
        ("probe", &PROBE),
        ("check", &CHECK),
        ("env-file", &ENV_FILE_CMD),
        ("new-secret", &NEW_SECRET),
    ],
};

pub(crate) fn print_exit(exit: &Exit) -> i32 {
    if !exit.stdout.is_empty() {
        let mut out = std::io::stdout().lock();
        best_effort::said(out.write_all(exit.stdout.as_bytes()));
        best_effort::said(out.flush());
    }
    if !exit.stderr.is_empty() {
        best_effort::said(std::io::stderr().write_all(exit.stderr.as_bytes()));
    }
    exit.code
}

pub(crate) fn crash(c: &Crash) -> i32 {
    best_effort::said(std::io::stdout().flush());
    eprintln!(
        "Traceback (most recent call last):\n  (vulpine-frigate-relay port: no Python frames)\n{}",
        c.0
    );
    1
}

/// The process: exit code.
pub fn run_main(args: &[String]) -> i32 {
    // Import time: the config root's fall-back line (once), then the hermetic variables.
    let default_mqtt_env = roots::tilde(Root::Config, "mqtt.env");
    let mut ctx = match Ctx::from_env() {
        Ok(c) => c,
        Err(c) => return crash(&c),
    };
    let ns = match TOP.parse(args) {
        Ok(ns) => ns,
        Err(exit) => return print_exit(&exit),
    };
    match main_inner(&mut ctx, &ns, &default_mqtt_env) {
        Ok(code) => code,
        Err(c) => crash(&c),
    }
}

pub(crate) fn main_inner(
    ctx: &mut Ctx,
    ns: &vulpine_home::argparse::Namespace,
    default_mqtt_env: &str,
) -> Result<i32, Crash> {
    let command = ns.command.unwrap_or("");
    let url = ns.str("url").unwrap_or(DEFAULT_URL).to_string();
    let started: Result<(String, Vec<u32>), PyErr> = (|| {
        let env_file = resolve_env_file(ns.str("env_file"))?;
        if command == "new-secret" {
            let answer = new_secret(&env_file)?;
            println_flush(&pyjson::dumps(&sorted(&answer), None));
            return Ok((env_file, Vec::new()));
        }
        if command == "env-file" {
            let (owner, secret_set) = inspect_owner_only_env(&env_file)?;
            ctx.log(
                "env_file",
                vec![
                    ("env_file", Value::str(&env_file)),
                    ("source", Value::str(env_source(&env_file))),
                    ("secret_set", Value::Bool(secret_set)),
                    ("owner_only", Value::Bool(owner)),
                ],
            );
            return Ok((env_file, Vec::new()));
        }
        if !loopback_url(&url)? {
            return Err(value_error("the intake is loopback only"));
        }
        if command == "run" {
            validate_topic_prefix(ns.str("topic_prefix").unwrap_or("frigate"))?;
        }
        let secret = load_secret(&env_file)?;
        Ok((env_file, secret))
    })();
    let (env_file, secret) = match started {
        Ok(v) => v,
        Err(e) if e.is_oserror() || e.is_value_error() || e.name == "Error" => {
            ctx.log("not_started", vec![("reason", Value::str(&e.msg))]);
            return Ok(2);
        }
        Err(e) => return Err(Crash(e.last_line())),
    };
    match command {
        "new-secret" | "env-file" => Ok(0),
        "check" => {
            ctx.log(
                "ready",
                vec![
                    ("url", Value::str(&url)),
                    ("env_file", Value::str(&env_file)),
                ],
            );
            Ok(0)
        }
        "probe" => {
            let now_s = ctx.now() as i64;
            let msg_id = str_of(&format!("frigate-probe-{now_s}"));
            let (status, answer) =
                post(ctx, &url, &secret, &msg_id, &probe_body(now_s), Some(now_s))?;
            ctx.log(
                "probe",
                vec![
                    ("kind", Value::str(PROBE_KIND)),
                    ("status", Value::int(status)),
                    (
                        "reason",
                        answer.get("reason").cloned().unwrap_or(Value::Null),
                    ),
                ],
            );
            Ok(if status == 200 || status == 202 { 0 } else { 1 })
        }
        _ => {
            let mqtt_env = ns.str("mqtt_env").unwrap_or(default_mqtt_env);
            let prefix = ns.str("topic_prefix").unwrap_or("frigate");
            let mut relay = Relay::new(&url, secret);
            run(ctx, &mut relay, &pure_path(&expanduser(mqtt_env)), prefix)
        }
    }
}
