//! The command line, reproducing CPython 3.9's `argparse`
//! for exactly that parser: `roomctl [-h] {init,list,probe,discover,pause,
//! resume,speak,play} ...` and its eight subparsers. It reads required options (`--room`, `--text`, `--wav`), typed values
//! (`int` for `--volume`, `float` for `--settle-s`, `--timeout`,
//! `--fetch-timeout`) with argparse's conversion errors, and two flags that
//! share one destination (`--stream` / `--no-stream`). The help pages are the
//! 80-column rendering (help.rs).

use crate::help;
use crate::pyjson::{decimal_value, is_decimal, is_py_space, py_int, repr_str, str_of};

/// The subcommand.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Init,
    List,
    Probe,
    Discover,
    Pause,
    Resume,
    Speak,
    Play,
}

impl Command {
    pub fn word(self) -> &'static str {
        match self {
            Command::Init => "init",
            Command::List => "list",
            Command::Probe => "probe",
            Command::Discover => "discover",
            Command::Pause => "pause",
            Command::Resume => "resume",
            Command::Speak => "speak",
            Command::Play => "play",
        }
    }
}

/// What `roomctl` was asked for (the argparse Namespace).
#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub command: Command,
    pub force: bool,
    pub room: Option<String>,
    pub text: Option<String>,
    pub voice: Option<String>,
    /// `--mood`, the mood bank's mood every speech request asks for (an announcement's).
    pub mood: Option<String>,
    /// `--stream` (true) / `--no-stream` (false) / neither (None).
    pub stream: Option<bool>,
    pub volume: Option<i64>,
    pub base_volume: Option<i64>,
    pub clamp_volume: bool,
    /// `--quiet`: inside the gateway's quiet hours (the volume is capped, `clip_volume`).
    pub quiet: bool,
    pub owner: Option<String>,
    pub settle_s: f64,
    pub dry_run: bool,
    pub wav: Option<String>,
    pub timeout: f64,
    pub fetch_timeout: f64,
    pub alexa: bool,
}

/// Parsing stopped: print these and exit with `code`.
#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    Help,
    Force,
    Room,
    Text,
    Voice,
    Mood,
    Stream,
    NoStream,
    Volume,
    BaseVolume,
    ClampVolume,
    Quiet,
    Owner,
    SettleS,
    DryRun,
    Wav,
    Timeout,
    FetchTimeout,
    Alexa,
}

impl Act {
    /// `_get_action_name`.
    fn name(self) -> &'static str {
        match self {
            Act::Help => "-h/--help",
            Act::Force => "--force",
            Act::Room => "--room",
            Act::Text => "--text",
            Act::Voice => "--voice",
            Act::Mood => "--mood",
            Act::Stream => "--stream",
            Act::NoStream => "--no-stream",
            Act::Volume => "--volume",
            Act::BaseVolume => "--base-volume",
            Act::ClampVolume => "--clamp-volume",
            Act::Quiet => "--quiet",
            Act::Owner => "--owner",
            Act::SettleS => "--settle-s",
            Act::DryRun => "--dry-run",
            Act::Wav => "--wav",
            Act::Timeout => "--timeout",
            Act::FetchTimeout => "--fetch-timeout",
            Act::Alexa => "--alexa",
        }
    }

    /// 0 for the flags, 1 for the store actions.
    fn nargs(self) -> usize {
        match self {
            Act::Help
            | Act::Force
            | Act::Stream
            | Act::NoStream
            | Act::ClampVolume
            | Act::Quiet
            | Act::DryRun
            | Act::Alexa => 0,
            _ => 1,
        }
    }
}

struct Parser {
    prog: &'static str,
    usage: &'static str,
    help: &'static str,
    /// `_option_string_actions`, in insertion order.
    options: &'static [(&'static str, Act)],
    /// The required options, in `_actions` order.
    required: &'static [Act],
    /// The top-level parser's required `command` positional (nargs=PARSER).
    has_command: bool,
}

const HELP_OPTS: [(&str, Act); 2] = [("-h", Act::Help), ("--help", Act::Help)];

const TOP: Parser = Parser {
    prog: "roomctl",
    usage: help::TOP_USAGE,
    help: help::TOP_HELP,
    options: &HELP_OPTS,
    required: &[],
    has_command: true,
};

const INIT: Parser = Parser {
    prog: "roomctl init",
    usage: help::INIT_USAGE,
    help: help::INIT_HELP,
    options: &[
        ("-h", Act::Help),
        ("--help", Act::Help),
        ("--force", Act::Force),
    ],
    required: &[],
    has_command: false,
};

const LIST: Parser = Parser {
    prog: "roomctl list",
    usage: help::LIST_USAGE,
    help: help::LIST_HELP,
    options: &HELP_OPTS,
    required: &[],
    has_command: false,
};

const ROOM_OPTS: [(&str, Act); 3] = [
    ("-h", Act::Help),
    ("--help", Act::Help),
    ("--room", Act::Room),
];

const PROBE: Parser = Parser {
    prog: "roomctl probe",
    usage: help::PROBE_USAGE,
    help: help::PROBE_HELP,
    options: &ROOM_OPTS,
    required: &[Act::Room],
    has_command: false,
};

const DISCOVER: Parser = Parser {
    prog: "roomctl discover",
    usage: help::DISCOVER_USAGE,
    help: help::DISCOVER_HELP,
    options: &[
        ("-h", Act::Help),
        ("--help", Act::Help),
        ("--timeout", Act::Timeout),
        ("--fetch-timeout", Act::FetchTimeout),
        ("--alexa", Act::Alexa),
    ],
    required: &[],
    has_command: false,
};

const PAUSE: Parser = Parser {
    prog: "roomctl pause",
    usage: help::PAUSE_USAGE,
    help: help::PAUSE_HELP,
    options: &ROOM_OPTS,
    required: &[Act::Room],
    has_command: false,
};

const RESUME: Parser = Parser {
    prog: "roomctl resume",
    usage: help::RESUME_USAGE,
    help: help::RESUME_HELP,
    options: &ROOM_OPTS,
    required: &[Act::Room],
    has_command: false,
};

const SPEAK: Parser = Parser {
    prog: "roomctl speak",
    usage: help::SPEAK_USAGE,
    help: help::SPEAK_HELP,
    options: &[
        ("-h", Act::Help),
        ("--help", Act::Help),
        ("--room", Act::Room),
        ("--text", Act::Text),
        ("--voice", Act::Voice),
        ("--mood", Act::Mood),
        ("--stream", Act::Stream),
        ("--no-stream", Act::NoStream),
        ("--volume", Act::Volume),
        ("--base-volume", Act::BaseVolume),
        ("--clamp-volume", Act::ClampVolume),
        ("--quiet", Act::Quiet),
        ("--owner", Act::Owner),
        ("--settle-s", Act::SettleS),
        ("--dry-run", Act::DryRun),
    ],
    required: &[Act::Room, Act::Text],
    has_command: false,
};

const PLAY: Parser = Parser {
    prog: "roomctl play",
    usage: help::PLAY_USAGE,
    help: help::PLAY_HELP,
    options: &[
        ("-h", Act::Help),
        ("--help", Act::Help),
        ("--room", Act::Room),
        ("--wav", Act::Wav),
        ("--volume", Act::Volume),
        ("--base-volume", Act::BaseVolume),
        ("--clamp-volume", Act::ClampVolume),
        ("--quiet", Act::Quiet),
        ("--owner", Act::Owner),
        ("--settle-s", Act::SettleS),
        ("--dry-run", Act::DryRun),
    ],
    required: &[Act::Room, Act::Wav],
    has_command: false,
};

/// One interpretation of an option string: (action, option string, explicit arg).
type Tuple = (Option<Act>, String, Option<String>);

/// An `ArgumentError`: the action's name (or none) and the message.
struct ArgError(Option<&'static str>, String);

enum Stop {
    Error(ArgError),
    Exit(Exit),
}

impl From<ArgError> for Stop {
    fn from(e: ArgError) -> Self {
        Stop::Error(e)
    }
}

#[derive(Default)]
struct Namespace {
    command: Option<Command>,
    force: bool,
    room: Option<String>,
    text: Option<String>,
    voice: Option<String>,
    mood: Option<String>,
    stream: Option<bool>,
    volume: Option<i64>,
    base_volume: Option<i64>,
    clamp_volume: bool,
    quiet: bool,
    owner: Option<String>,
    settle_s: Option<f64>,
    dry_run: bool,
    wav: Option<String>,
    timeout: Option<f64>,
    fetch_timeout: Option<f64>,
    alexa: bool,
    seen: Vec<Act>,
    unrecognized: Vec<String>,
}

fn nth_char(s: &str, n: usize) -> Option<char> {
    s.chars().nth(n)
}

/// `_negative_number_matcher.match` (`^-\d+$|^-\d*\.\d+$`, `$` also before a
/// final newline, `\d` any Unicode decimal).
fn looks_negative(s: &str) -> bool {
    let body = s.strip_suffix('\n').unwrap_or(s);
    let Some(rest) = body.strip_prefix('-') else {
        return false;
    };
    let digit = |c: char| is_decimal(u32::from(c));
    if !rest.is_empty() && rest.chars().all(digit) {
        return true;
    }
    match rest.split_once('.') {
        Some((int, frac)) => int.chars().all(digit) && !frac.is_empty() && frac.chars().all(digit),
        None => false,
    }
}

/// Python's `float(text)`: whitespace stripped, Unicode decimal digits read
/// as ASCII, `_` only between digits, `inf` / `infinity` / `nan` in any case.
pub fn py_float(text: &str) -> Option<f64> {
    let mut ascii = String::new();
    for c in text.chars() {
        let cp = u32::from(c);
        if is_py_space(cp) {
            ascii.push(' ');
        } else if c.is_ascii() {
            ascii.push(c);
        } else if let Some(d) = decimal_value(cp) {
            ascii.push(char::from_digit(d, 10)?);
        } else {
            return None;
        }
    }
    let t = ascii.trim_matches(' ');
    if t.contains(' ') {
        return None;
    }
    let bytes = t.as_bytes();
    for (k, b) in bytes.iter().enumerate() {
        if *b == b'_' {
            let before = k > 0 && bytes[k - 1].is_ascii_digit();
            let after = bytes.get(k + 1).is_some_and(u8::is_ascii_digit);
            if !before || !after {
                return None;
            }
        }
    }
    let t = t.replace('_', "");
    let lower = t.to_ascii_lowercase();
    let unsigned = lower.trim_start_matches(['+', '-']);
    if lower.len() - unsigned.len() > 1 {
        return None;
    }
    match unsigned {
        "inf" | "infinity" | "nan" => {}
        _ if !unsigned.is_empty()
            && unsigned
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'+' | b'-')) => {}
        _ => return None,
    }
    t.parse::<f64>().ok()
}

impl Parser {
    fn lookup(&self, option: &str) -> Option<Act> {
        self.options
            .iter()
            .find(|(name, _)| *name == option)
            .map(|(_, act)| *act)
    }

    fn error_exit(&self, message: String) -> Exit {
        Exit {
            code: 2,
            stdout: String::new(),
            stderr: format!("{}{}: error: {message}\n", self.usage, self.prog),
        }
    }

    fn error(&self, err: ArgError) -> Exit {
        let message = match err.0 {
            Some(name) => format!("argument {name}: {}", err.1),
            None => err.1,
        };
        self.error_exit(message)
    }

    fn help_exit(&self) -> Exit {
        Exit {
            code: 0,
            stdout: self.help.to_string(),
            stderr: String::new(),
        }
    }

    fn get_option_tuples(&self, arg: &str) -> Vec<Tuple> {
        let mut out = Vec::new();
        if nth_char(arg, 1) == Some('-') {
            let (prefix, explicit) = match arg.split_once('=') {
                Some((p, e)) => (p.to_string(), Some(e.to_string())),
                None => (arg.to_string(), None),
            };
            for (name, act) in self.options {
                if name.starts_with(prefix.as_str()) {
                    out.push((Some(*act), name.to_string(), explicit.clone()));
                }
            }
        } else {
            let short: String = arg.chars().take(2).collect();
            let short_explicit: String = arg.chars().skip(2).collect();
            for (name, act) in self.options {
                if *name == short {
                    out.push((Some(*act), name.to_string(), Some(short_explicit.clone())));
                } else if name.starts_with(arg) {
                    out.push((Some(*act), name.to_string(), None));
                }
            }
        }
        out
    }

    /// `_parse_optional`; an ambiguous prefix exits through `self.error`.
    fn parse_optional(&self, arg: &str) -> Result<Option<Tuple>, Exit> {
        if !arg.starts_with('-') {
            return Ok(None);
        }
        if let Some(act) = self.lookup(arg) {
            return Ok(Some((Some(act), arg.to_string(), None)));
        }
        if arg.chars().count() == 1 {
            return Ok(None);
        }
        if let Some((option, explicit)) = arg.split_once('=') {
            if let Some(act) = self.lookup(option) {
                return Ok(Some((
                    Some(act),
                    option.to_string(),
                    Some(explicit.to_string()),
                )));
            }
        }
        let tuples = self.get_option_tuples(arg);
        if tuples.len() > 1 {
            let matches: Vec<&str> = tuples.iter().map(|t| t.1.as_str()).collect();
            return Err(self.error_exit(format!(
                "ambiguous option: {arg} could match {}",
                matches.join(", ")
            )));
        }
        if let Some(only) = tuples.into_iter().next() {
            return Ok(Some(only));
        }
        if looks_negative(arg) || arg.contains(' ') {
            return Ok(None);
        }
        Ok(Some((None, arg.to_string(), None)))
    }

    fn take_option(&self, ns: &mut Namespace, act: Act, args: &[String]) -> Result<(), Stop> {
        let float = |value: &str| {
            py_float(value).ok_or_else(|| {
                ArgError(
                    Some(act.name()),
                    format!("invalid float value: {}", repr_str(&str_of(value))),
                )
            })
        };
        // a store action's value is converted before the action runs
        match act {
            Act::Help => return Err(Stop::Exit(self.help_exit())),
            Act::Force => ns.force = true,
            Act::Room => ns.room = Some(args[0].clone()),
            Act::Text => ns.text = Some(args[0].clone()),
            Act::Voice => ns.voice = Some(args[0].clone()),
            Act::Mood => ns.mood = Some(args[0].clone()),
            Act::Stream => ns.stream = Some(true),
            Act::NoStream => ns.stream = Some(false),
            Act::Volume => {
                let parsed = py_int(&str_of(&args[0])).and_then(|s| s.parse::<i64>().ok());
                ns.volume = Some(parsed.ok_or_else(|| {
                    ArgError(
                        Some(act.name()),
                        format!("invalid int value: {}", repr_str(&str_of(&args[0]))),
                    )
                })?);
            }
            Act::BaseVolume => {
                let parsed = py_int(&str_of(&args[0])).and_then(|s| s.parse::<i64>().ok());
                ns.base_volume = Some(parsed.ok_or_else(|| {
                    ArgError(
                        Some(act.name()),
                        format!("invalid int value: {}", repr_str(&str_of(&args[0]))),
                    )
                })?);
            }
            Act::ClampVolume => ns.clamp_volume = true,
            Act::Quiet => ns.quiet = true,
            Act::Owner => ns.owner = Some(args[0].clone()),
            Act::SettleS => ns.settle_s = Some(float(&args[0])?),
            Act::DryRun => ns.dry_run = true,
            Act::Wav => ns.wav = Some(args[0].clone()),
            Act::Timeout => ns.timeout = Some(float(&args[0])?),
            Act::FetchTimeout => ns.fetch_timeout = Some(float(&args[0])?),
            Act::Alexa => ns.alexa = true,
        }
        ns.seen.push(act);
        Ok(())
    }

    /// The `command` positional's action: the choice check, then the subparser.
    fn take_command(&self, ns: &mut Namespace, values: &[String]) -> Result<(), Stop> {
        let (command, sub) = match values[0].as_str() {
            "init" => (Command::Init, &INIT),
            "list" => (Command::List, &LIST),
            "probe" => (Command::Probe, &PROBE),
            "discover" => (Command::Discover, &DISCOVER),
            "pause" => (Command::Pause, &PAUSE),
            "resume" => (Command::Resume, &RESUME),
            "speak" => (Command::Speak, &SPEAK),
            "play" => (Command::Play, &PLAY),
            other => {
                return Err(ArgError(
                    Some("command"),
                    format!(
                        "invalid choice: {} (choose from 'init', 'list', 'probe', 'discover', \
                         'pause', 'resume', 'speak', 'play')",
                        repr_str(&str_of(other))
                    ),
                )
                .into())
            }
        };
        ns.command = Some(command);
        let (sub_ns, extras) = sub.parse_known_args(&values[1..]).map_err(Stop::Exit)?;
        ns.force = sub_ns.force;
        ns.room = sub_ns.room;
        ns.text = sub_ns.text;
        ns.voice = sub_ns.voice;
        ns.mood = sub_ns.mood;
        ns.stream = sub_ns.stream;
        ns.volume = sub_ns.volume;
        ns.base_volume = sub_ns.base_volume;
        ns.clamp_volume = sub_ns.clamp_volume;
        ns.quiet = sub_ns.quiet;
        ns.owner = sub_ns.owner;
        ns.settle_s = sub_ns.settle_s;
        ns.dry_run = sub_ns.dry_run;
        ns.wav = sub_ns.wav;
        ns.timeout = sub_ns.timeout;
        ns.fetch_timeout = sub_ns.fetch_timeout;
        ns.alexa = sub_ns.alexa;
        ns.unrecognized.extend(extras);
        Ok(())
    }

    /// `parse_known_args`: an `ArgumentError` becomes this parser's usage +
    /// error and exit 2.
    fn parse_known_args(&self, args: &[String]) -> Result<(Namespace, Vec<String>), Exit> {
        let mut ns = Namespace::default();
        match self.parse_inner(args, &mut ns) {
            Ok(mut extras) => {
                extras.append(&mut ns.unrecognized);
                Ok((ns, extras))
            }
            Err(Stop::Exit(exit)) => Err(exit),
            Err(Stop::Error(err)) => Err(self.error(err)),
        }
    }

    fn parse_inner(&self, args: &[String], ns: &mut Namespace) -> Result<Vec<String>, Stop> {
        // the 'O' / 'A' / '-' pattern and the option tuples by index
        let mut pattern: Vec<char> = Vec::with_capacity(args.len());
        let mut tuples: Vec<Option<Tuple>> = vec![None; args.len()];
        let mut after_dashes = false;
        for (i, arg) in args.iter().enumerate() {
            if after_dashes {
                pattern.push('A');
            } else if arg == "--" {
                pattern.push('-');
                after_dashes = true;
            } else if let Some(t) = self.parse_optional(arg).map_err(Stop::Exit)? {
                tuples[i] = Some(t);
                pattern.push('O');
            } else {
                pattern.push('A');
            }
        }
        let is_option = |i: usize| tuples.get(i).is_some_and(Option::is_some);
        let max_option = (0..args.len()).rev().find(|&i| is_option(i));
        let mut extras: Vec<String> = Vec::new();
        let mut command_pending = self.has_command;

        // consume_positionals: the PARSER positional `(-*A[-AO]*)` takes
        // everything from `start` when the rest begins with `-*A`.
        let mut consume_positionals = |start: usize, ns: &mut Namespace| -> Result<usize, Stop> {
            if !command_pending {
                return Ok(start);
            }
            let rest = &pattern[start..];
            let dashes = rest.iter().take_while(|c| **c == '-').count();
            if rest.get(dashes) != Some(&'A') {
                return Ok(start);
            }
            command_pending = false;
            self.take_command(ns, &args[start..])?;
            Ok(args.len())
        };

        let mut start = 0usize;
        if let Some(max_option) = max_option {
            while start <= max_option {
                let mut next = start;
                while next <= max_option && !is_option(next) {
                    next += 1;
                }
                if start != next {
                    let end = consume_positionals(start, ns)?;
                    if end > start {
                        start = end;
                        continue;
                    }
                }
                if !is_option(start) {
                    extras.extend(args[start..next].iter().cloned());
                    start = next;
                }
                let tuple = tuples[start].clone().unwrap_or((None, String::new(), None));
                start = self.consume_optional(start, args, &pattern, tuple, ns, &mut extras)?;
            }
        }
        let stop = consume_positionals(start, ns)?;
        extras.extend(args[stop.min(args.len())..].iter().cloned());

        if self.has_command && ns.command.is_none() {
            return Err(Stop::Exit(self.error_exit(
                "the following arguments are required: command".to_string(),
            )));
        }
        let missing: Vec<&str> = self
            .required
            .iter()
            .filter(|act| !ns.seen.contains(act))
            .map(|act| act.name())
            .collect();
        if !missing.is_empty() {
            return Err(Stop::Exit(self.error_exit(format!(
                "the following arguments are required: {}",
                missing.join(", ")
            ))));
        }
        Ok(extras)
    }

    fn consume_optional(
        &self,
        start: usize,
        args: &[String],
        pattern: &[char],
        tuple: Tuple,
        ns: &mut Namespace,
        extras: &mut Vec<String>,
    ) -> Result<usize, Stop> {
        let (mut act, mut option, mut explicit) = tuple;
        let mut actions: Vec<(Act, Vec<String>)> = Vec::new();
        let stop;
        loop {
            let Some(a) = act else {
                extras.push(args[start].clone());
                return Ok(start + 1);
            };
            if let Some(exp) = explicit.clone() {
                let arg_count = a.nargs();
                if arg_count == 0 && nth_char(&option, 1) != Some('-') {
                    actions.push((a, Vec::new()));
                    let Some(first) = exp.chars().next() else {
                        return Err(Stop::Exit(Exit {
                            code: 1,
                            stdout: String::new(),
                            stderr: "Traceback (most recent call last):\n  (roomctl port: no Python frames)\nIndexError: string index out of range\n".to_string(),
                        }));
                    };
                    let candidate: String =
                        format!("{}{first}", nth_char(&option, 0).unwrap_or('-'));
                    let tail: String = exp.chars().skip(1).collect();
                    match self.lookup(&candidate) {
                        Some(next_act) => {
                            act = Some(next_act);
                            option = candidate;
                            explicit = (!tail.is_empty()).then_some(tail);
                        }
                        None => {
                            return Err(ArgError(
                                Some(a.name()),
                                format!("ignored explicit argument {}", repr_str(&str_of(&exp))),
                            )
                            .into())
                        }
                    }
                } else if arg_count == 1 {
                    stop = start + 1;
                    actions.push((a, vec![exp]));
                    break;
                } else {
                    return Err(ArgError(
                        Some(a.name()),
                        format!("ignored explicit argument {}", repr_str(&str_of(&exp))),
                    )
                    .into());
                }
            } else {
                let begin = start + 1;
                let count = a.nargs();
                if count == 1 && pattern.get(begin) != Some(&'A') {
                    return Err(
                        ArgError(Some(a.name()), "expected one argument".to_string()).into(),
                    );
                }
                stop = begin + count;
                actions.push((a, args[begin..stop].to_vec()));
                break;
            }
        }
        for (a, values) in actions {
            self.take_option(ns, a, &values)?;
        }
        Ok(stop)
    }
}

/// `parser.parse_args(argv)`: the parsed arguments, or what to print and the
/// exit code.
pub fn parse(argv: &[String]) -> Result<Args, Exit> {
    let (ns, extras) = TOP.parse_known_args(argv)?;
    if !extras.is_empty() {
        return Err(TOP.error(ArgError(
            None,
            format!("unrecognized arguments: {}", extras.join(" ")),
        )));
    }
    Ok(Args {
        command: ns.command.unwrap_or(Command::List),
        force: ns.force,
        room: ns.room,
        text: ns.text,
        voice: ns.voice,
        mood: ns.mood,
        stream: ns.stream,
        volume: ns.volume,
        base_volume: ns.base_volume,
        clamp_volume: ns.clamp_volume,
        quiet: ns.quiet,
        owner: ns.owner,
        settle_s: ns.settle_s.unwrap_or(8.0),
        dry_run: ns.dry_run,
        wav: ns.wav,
        timeout: ns.timeout.unwrap_or(3.5),
        fetch_timeout: ns.fetch_timeout.unwrap_or(5.0),
        alexa: ns.alexa,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<Args, Exit> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn the_gateway_calls_parse() {
        let speak = run(&[
            "speak",
            "--room",
            "office",
            "--text",
            "hello",
            "--owner",
            "s-1",
            "--settle-s",
            "6",
        ])
        .unwrap();
        assert_eq!(speak.command, Command::Speak);
        assert_eq!(speak.room.as_deref(), Some("office"));
        assert_eq!(speak.settle_s, 6.0);
        assert_eq!(speak.stream, None);
        let pause = run(&["pause", "--ro", "kitchen"]).unwrap();
        assert_eq!(pause.command, Command::Pause);
        assert_eq!(
            run(&["speak", "--room", "x", "--text", "y", "--no"])
                .unwrap()
                .stream,
            Some(false)
        );
    }

    #[test]
    fn errors_carry_the_subparser_prog_and_exit() {
        let missing = run(&["speak"]).unwrap_err();
        assert_eq!(missing.code, 2);
        assert!(missing.stderr.ends_with(
            "roomctl speak: error: the following arguments are required: --room, --text\n"
        ));
        let ambiguous = run(&["speak", "--room", "x", "--text", "y", "--vo", "1"]).unwrap_err();
        assert!(ambiguous
            .stderr
            .ends_with("ambiguous option: --vo could match --voice, --volume\n"));
        let volume = run(&["speak", "--volume", "x", "-h"]).unwrap_err();
        assert!(volume
            .stderr
            .ends_with("argument --volume: invalid int value: 'x'\n"));
    }

    /// The gateway passes `--quiet` inside `[announcements] quiet_hours`, so a
    /// room speak's volume is capped there; `speak` and `play` take it, nothing else does.
    #[test]
    fn speak_and_play_take_quiet() {
        let quiet = run(&["speak", "--room", "x", "--text", "y", "--quiet"]);
        assert!(quiet.is_ok(), "{quiet:?}");
        assert!(run(&["play", "--room", "x", "--wav", "w.wav", "--quiet"]).is_ok());
        assert!(run(&["pause", "--room", "x", "--quiet"]).is_err());

        let speak = run(&[
            "speak",
            "--room",
            "x",
            "--text",
            "y",
            "--base-volume",
            "32",
            "--clamp-volume",
        ])
        .unwrap();
        assert_eq!(speak.base_volume, Some(32));
        assert!(speak.clamp_volume);
        let play = run(&[
            "play",
            "--room",
            "x",
            "--wav",
            "w.wav",
            "--base-volume",
            "28",
            "--clamp-volume",
        ])
        .unwrap();
        assert_eq!(play.base_volume, Some(28));
        assert!(play.clamp_volume);
        assert!(run(&[
            "speak",
            "--room",
            "x",
            "--text",
            "y",
            "--base-volume",
            "loud"
        ])
        .is_err());
    }

    #[test]
    fn float_reads_like_python() {
        assert_eq!(py_float(" 1_0.5 "), Some(10.5));
        assert_eq!(py_float("\u{663}"), Some(3.0));
        assert!(py_float("INFINITY").unwrap().is_infinite());
        assert_eq!(py_float("1__0"), None);
        assert_eq!(py_float("1s"), None);
        assert_eq!(py_float(""), None);
    }
}
