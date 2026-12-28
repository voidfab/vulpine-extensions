//! CPython 3.9's `argparse` for the tools' parsers, table-driven:
//! `_parse_optional`
//! (an ambiguous abbreviation refused while the arguments are classified),
//! `_get_option_tuples`, `consume_optional` (the 3.9 split of an explicit
//! argument on a single-dash flag; `-h=` raises IndexError), the PARSER
//! positional (`--` stays in the subcommand's values), the required-options
//! check and the unrecognized-arguments pass. The help pages are its
//! 80-column renderings.

use crate::pyjson::{decimal_value, is_decimal, is_py_space, repr_str, str_of};

/// What an option does when it is consumed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Help,
    /// `store` (one argument, a string).
    Store,
    /// `store` with `type=float`.
    StoreFloat,
    /// `store` with `type=int` (the value a normalised decimal literal).
    StoreInt,
    /// `store_true`.
    StoreTrue,
    /// `store` with `choices=` (checked after the value is taken; never abbreviated).
    Choice(&'static [&'static str]),
    /// `store` with `nargs=2` (visionctl's `--events PREVIOUS CURRENT`).
    Store2,
    /// `argparse.BooleanOptionalAction` (3.9): `--x` sets true, `--no-x` false; both names are this option's.
    BoolOptional,
}

/// One `add_argument` call: its option strings (in order), its kind, its
/// `dest` and whether it is `required`.
#[derive(Debug, Clone, Copy)]
pub struct Opt {
    pub names: &'static [&'static str],
    pub kind: Kind,
    pub dest: &'static str,
    pub required: bool,
}

/// One parser: its prog, usage and help text, its options in insertion
/// order and, for a top-level parser, its subcommands.
#[derive(Debug)]
pub struct Parser {
    pub prog: &'static str,
    pub usage: &'static str,
    pub help: &'static str,
    pub opts: &'static [Opt],
    pub commands: &'static [(&'static str, &'static Parser)],
}

const HELP: Opt = Opt {
    names: &["-h", "--help"],
    kind: Kind::Help,
    dest: "help",
    required: false,
};

/// A parsed value.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Float(f64),
    /// `int(text)` as a normalised decimal literal (any size).
    Int(String),
    Bool(bool),
    /// `nargs=2`'s list.
    List(Vec<String>),
}

/// `parse_args`'s namespace: the chosen command and every stored dest.
#[derive(Debug, Default)]
pub struct Namespace {
    pub command: Option<&'static str>,
    pub values: Vec<(&'static str, Val)>,
    /// `seen_actions`: the options consumed, for the required check.
    seen: Vec<usize>,
}

impl Namespace {
    fn set(&mut self, dest: &'static str, value: Val) {
        if let Some(slot) = self.values.iter_mut().find(|(d, _)| *d == dest) {
            slot.1 = value;
        } else {
            self.values.push((dest, value));
        }
    }

    pub fn str(&self, dest: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(d, _)| *d == dest)
            .and_then(|(_, v)| match v {
                Val::Str(s) => Some(s.as_str()),
                _ => None,
            })
    }

    pub fn float(&self, dest: &str) -> Option<f64> {
        self.values
            .iter()
            .find(|(d, _)| *d == dest)
            .and_then(|(_, v)| match v {
                Val::Float(x) => Some(*x),
                _ => None,
            })
    }

    pub fn int(&self, dest: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(d, _)| *d == dest)
            .and_then(|(_, v)| match v {
                Val::Int(s) => Some(s.as_str()),
                _ => None,
            })
    }

    /// A stored bool (`store_true`, `BooleanOptionalAction`), `None` when the option was not given.
    pub fn bool(&self, dest: &str) -> Option<bool> {
        self.values
            .iter()
            .find(|(d, _)| *d == dest)
            .and_then(|(_, v)| match v {
                Val::Bool(b) => Some(*b),
                _ => None,
            })
    }

    /// A stored `nargs=2` list.
    pub fn list(&self, dest: &str) -> Option<&[String]> {
        self.values
            .iter()
            .find(|(d, _)| *d == dest)
            .and_then(|(_, v)| match v {
                Val::List(items) => Some(items.as_slice()),
                _ => None,
            })
    }

    pub fn flag(&self, dest: &str) -> bool {
        self.values
            .iter()
            .any(|(d, v)| *d == dest && *v == Val::Bool(true))
    }
}

/// Parsing stopped: print these and exit with `code`.
#[derive(Debug, Clone, PartialEq)]
pub struct Exit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// One interpretation of an option string: (option index, option string, explicit arg).
type Tuple = (Option<usize>, String, Option<String>);

/// An `ArgumentError`: the action's name (or none) and the message.
struct ArgError(Option<String>, String);

enum Stop {
    Error(ArgError),
    Exit(Exit),
}

impl From<ArgError> for Stop {
    fn from(e: ArgError) -> Self {
        Stop::Error(e)
    }
}

/// The IndexError the 3.9 parser raises on `-h=`: a traceback, exit 1.
const INDEX_ERROR: &str = "IndexError: string index out of range";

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
    /// `_option_string_actions` in insertion order: `-h`, `--help`, then each option's strings.
    fn strings(&self) -> impl Iterator<Item = (&'static str, usize)> + '_ {
        HELP.names.iter().map(|n| (*n, usize::MAX)).chain(
            self.opts
                .iter()
                .enumerate()
                .flat_map(|(k, o)| o.names.iter().map(move |n| (*n, k))),
        )
    }

    fn opt(&self, k: usize) -> &Opt {
        if k == usize::MAX {
            &HELP
        } else {
            &self.opts[k]
        }
    }

    fn lookup(&self, option: &str) -> Option<usize> {
        self.strings()
            .find(|(name, _)| *name == option)
            .map(|(_, k)| k)
    }

    /// `_get_action_name`: the option strings joined by `/`.
    fn action_name(&self, k: usize) -> String {
        self.opt(k).names.join("/")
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

    fn get_option_tuples(&self, arg: &str) -> Vec<Tuple> {
        let mut out = Vec::new();
        if nth_char(arg, 1) == Some('-') {
            let (prefix, explicit) = match arg.split_once('=') {
                Some((p, e)) => (p.to_string(), Some(e.to_string())),
                None => (arg.to_string(), None),
            };
            for (name, k) in self.strings() {
                if name.starts_with(prefix.as_str()) {
                    out.push((Some(k), name.to_string(), explicit.clone()));
                }
            }
        } else {
            let short: String = arg.chars().take(2).collect();
            let short_explicit: String = arg.chars().skip(2).collect();
            for (name, k) in self.strings() {
                if name == short {
                    out.push((Some(k), name.to_string(), Some(short_explicit.clone())));
                } else if name.starts_with(arg) {
                    out.push((Some(k), name.to_string(), None));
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
        if let Some(k) = self.lookup(arg) {
            return Ok(Some((Some(k), arg.to_string(), None)));
        }
        if arg.chars().count() == 1 {
            return Ok(None);
        }
        if let Some((option, explicit)) = arg.split_once('=') {
            if let Some(k) = self.lookup(option) {
                return Ok(Some((
                    Some(k),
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

    fn nargs(&self, k: usize) -> usize {
        match self.opt(k).kind {
            Kind::Store | Kind::StoreFloat | Kind::StoreInt | Kind::Choice(_) => 1,
            Kind::Store2 => 2,
            Kind::Help | Kind::StoreTrue | Kind::BoolOptional => 0,
        }
    }

    fn take_option(
        &self,
        ns: &mut Namespace,
        k: usize,
        option: &str,
        args: &[String],
    ) -> Result<(), Stop> {
        let opt = self.opt(k);
        match opt.kind {
            Kind::Choice(choices) => {
                if !choices.contains(&args[0].as_str()) {
                    let listed: Vec<String> = choices.iter().map(|c| format!("'{c}'")).collect();
                    return Err(ArgError(
                        Some(self.action_name(k)),
                        format!(
                            "invalid choice: {} (choose from {})",
                            repr_str(&str_of(&args[0])),
                            listed.join(", ")
                        ),
                    )
                    .into());
                }
                ns.set(opt.dest, Val::Str(args[0].clone()));
            }
            Kind::Store2 => ns.set(opt.dest, Val::List(args.to_vec())),
            Kind::BoolOptional => ns.set(opt.dest, Val::Bool(!option.starts_with("--no-"))),
            Kind::Help => {
                return Err(Stop::Exit(Exit {
                    code: 0,
                    stdout: self.help.to_string(),
                    stderr: String::new(),
                }));
            }
            Kind::Store => ns.set(opt.dest, Val::Str(args[0].clone())),
            Kind::StoreTrue => ns.set(opt.dest, Val::Bool(true)),
            Kind::StoreInt => match crate::pyjson::py_int(&str_of(&args[0])) {
                Some(n) => ns.set(opt.dest, Val::Int(n)),
                None => {
                    return Err(ArgError(
                        Some(self.action_name(k)),
                        format!("invalid int value: {}", repr_str(&str_of(&args[0]))),
                    )
                    .into())
                }
            },
            Kind::StoreFloat => match py_float(&args[0]) {
                Some(x) => ns.set(opt.dest, Val::Float(x)),
                None => {
                    return Err(ArgError(
                        Some(self.action_name(k)),
                        format!("invalid float value: {}", repr_str(&str_of(&args[0]))),
                    )
                    .into())
                }
            },
        }
        Ok(())
    }

    /// The `command` positional's action: the choice check, then the subparser.
    fn take_command(
        &self,
        ns: &mut Namespace,
        values: &[String],
        extras: &mut Vec<String>,
    ) -> Result<(), Stop> {
        let Some((name, sub)) = self.commands.iter().find(|(name, _)| *name == values[0]) else {
            let choices: Vec<String> = self
                .commands
                .iter()
                .map(|(n, _)| format!("'{n}'"))
                .collect();
            return Err(ArgError(
                Some("command".to_string()),
                format!(
                    "invalid choice: {} (choose from {})",
                    repr_str(&str_of(&values[0])),
                    choices.join(", ")
                ),
            )
            .into());
        };
        ns.command = Some(name);
        let (sub_ns, mut sub_extras) = sub.parse_known_args(&values[1..]).map_err(Stop::Exit)?;
        for (dest, value) in sub_ns.values {
            ns.set(dest, value);
        }
        extras.append(&mut sub_extras);
        Ok(())
    }

    /// `parse_known_args`: an `ArgumentError` becomes this parser's usage +
    /// error and exit 2.
    fn parse_known_args(&self, args: &[String]) -> Result<(Namespace, Vec<String>), Exit> {
        let mut ns = Namespace::default();
        match self.parse_inner(args, &mut ns) {
            Ok(extras) => Ok((ns, extras)),
            Err(Stop::Exit(exit)) => Err(exit),
            Err(Stop::Error(err)) => Err(self.error(err)),
        }
    }

    fn parse_inner(&self, args: &[String], ns: &mut Namespace) -> Result<Vec<String>, Stop> {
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
        let mut command_extras: Vec<String> = Vec::new();
        let mut command_pending = !self.commands.is_empty();

        // consume_positionals: the PARSER positional `(-*A[-AO]*)` takes
        // everything from `start` when the rest begins with `-*A`.
        let mut consume_positionals = |start: usize,
                                       ns: &mut Namespace,
                                       command_extras: &mut Vec<String>|
         -> Result<usize, Stop> {
            if !command_pending {
                return Ok(start);
            }
            let rest = &pattern[start..];
            let dashes = rest.iter().take_while(|c| **c == '-').count();
            if rest.get(dashes) != Some(&'A') {
                return Ok(start);
            }
            command_pending = false;
            self.take_command(ns, &args[start..], command_extras)?;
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
                    let end = consume_positionals(start, ns, &mut command_extras)?;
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
        let stop = consume_positionals(start, ns, &mut command_extras)?;
        extras.extend(args[stop.min(args.len())..].iter().cloned());

        let mut missing: Vec<String> = self
            .opts
            .iter()
            .enumerate()
            .filter(|(k, o)| o.required && !ns.seen.contains(k))
            .map(|(_, o)| o.names.join("/"))
            .collect();
        if command_pending {
            missing.push("command".to_string());
        }
        if !missing.is_empty() {
            return Err(Stop::Exit(self.error_exit(format!(
                "the following arguments are required: {}",
                missing.join(", ")
            ))));
        }
        extras.append(&mut command_extras);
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
        let mut actions: Vec<(usize, String, Vec<String>)> = Vec::new();
        let stop;
        loop {
            let Some(a) = act else {
                extras.push(args[start].clone());
                return Ok(start + 1);
            };
            if let Some(exp) = explicit.clone() {
                let arg_count = self.nargs(a);
                if arg_count == 2 {
                    // match_argument(action, 'A') against `(AA)`: argparse's nargs error, raised first.
                    return Err(ArgError(
                        Some(self.action_name(a)),
                        "expected 2 arguments".to_string(),
                    )
                    .into());
                }
                if arg_count == 0 && nth_char(&option, 1) != Some('-') {
                    actions.push((a, option.clone(), Vec::new()));
                    let Some(first) = exp.chars().next() else {
                        return Err(Stop::Exit(Exit {
                            code: 1,
                            stdout: String::new(),
                            stderr: format!("Traceback (most recent call last):\n  (homectl: no Python frames)\n{INDEX_ERROR}\n"),
                        }));
                    };
                    let candidate: String =
                        format!("{}{first}", nth_char(&option, 0).unwrap_or('-'));
                    let tail: String = exp.chars().skip(1).collect();
                    match self.lookup(&candidate) {
                        Some(next) => {
                            act = Some(next);
                            option = candidate;
                            explicit = (!tail.is_empty()).then_some(tail);
                        }
                        None => {
                            return Err(ArgError(
                                Some(self.action_name(a)),
                                format!("ignored explicit argument {}", repr_str(&str_of(&exp))),
                            )
                            .into())
                        }
                    }
                } else if arg_count == 1 {
                    stop = start + 1;
                    actions.push((a, option.clone(), vec![exp]));
                    break;
                } else {
                    return Err(ArgError(
                        Some(self.action_name(a)),
                        format!("ignored explicit argument {}", repr_str(&str_of(&exp))),
                    )
                    .into());
                }
            } else {
                let begin = start + 1;
                let count = self.nargs(a);
                if count == 1 && pattern.get(begin) != Some(&'A') {
                    return Err(ArgError(
                        Some(self.action_name(a)),
                        "expected one argument".to_string(),
                    )
                    .into());
                }
                if count == 2
                    && (pattern.get(begin) != Some(&'A') || pattern.get(begin + 1) != Some(&'A'))
                {
                    return Err(ArgError(
                        Some(self.action_name(a)),
                        "expected 2 arguments".to_string(),
                    )
                    .into());
                }
                stop = begin + count;
                actions.push((a, option.clone(), args[begin..stop].to_vec()));
                break;
            }
        }
        for (a, option, values) in actions {
            if a != usize::MAX && !ns.seen.contains(&a) {
                ns.seen.push(a);
            }
            self.take_option(ns, a, &option, &values)?;
        }
        Ok(stop)
    }

    /// `parser.parse_args(argv)`: the namespace, or what to print and the exit code.
    pub fn parse(&self, argv: &[String]) -> Result<Namespace, Exit> {
        let (ns, extras) = self.parse_known_args(argv)?;
        if !extras.is_empty() {
            return Err(self.error(ArgError(
                None,
                format!("unrecognized arguments: {}", extras.join(" ")),
            )));
        }
        Ok(ns)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUB: Parser = Parser {
        prog: "t sub",
        usage: "usage: t sub [-h] --name NAME [--n2 N2] [--flag]\n",
        help: "SUBHELP\n",
        opts: &[
            Opt {
                names: &["--name"],
                kind: Kind::Store,
                dest: "name",
                required: true,
            },
            Opt {
                names: &["--n2"],
                kind: Kind::StoreFloat,
                dest: "n2",
                required: false,
            },
            Opt {
                names: &["--flag"],
                kind: Kind::StoreTrue,
                dest: "flag",
                required: false,
            },
        ],
        commands: &[],
    };
    const TOP: Parser = Parser {
        prog: "t",
        usage: "usage: t [-h] [--sock SOCK] {sub} ...\n",
        help: "TOPHELP\n",
        opts: &[Opt {
            names: &["--sock"],
            kind: Kind::Store,
            dest: "sock",
            required: false,
        }],
        commands: &[("sub", &SUB)],
    };

    fn run(args: &[&str]) -> Result<Namespace, Exit> {
        TOP.parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn options_values_and_abbreviations_parse() {
        let ns = run(&["--so=x", "sub", "--na", "a", "--n2", "-1.5", "--fl"]).unwrap();
        assert_eq!(ns.command, Some("sub"));
        assert_eq!(ns.str("sock"), Some("x"));
        assert_eq!(ns.str("name"), Some("a"));
        assert_eq!(ns.float("n2"), Some(-1.5));
        assert!(ns.flag("flag"));
    }

    #[test]
    fn errors_name_the_parser_that_raised_them() {
        let missing = run(&["sub"]).unwrap_err();
        assert_eq!(missing.code, 2);
        assert!(missing
            .stderr
            .ends_with("t sub: error: the following arguments are required: --name\n"));
        let ambiguous = run(&["sub", "--n", "x"]).unwrap_err();
        assert!(ambiguous
            .stderr
            .ends_with("ambiguous option: --n could match --name, --n2\n"));
        let unknown = run(&["sub", "--name", "a", "--zz"]).unwrap_err();
        assert!(unknown
            .stderr
            .ends_with("t: error: unrecognized arguments: --zz\n"));
        let float = run(&["sub", "--name", "a", "--n2", "x"]).unwrap_err();
        assert!(float
            .stderr
            .ends_with("argument --n2: invalid float value: 'x'\n"));
        assert_eq!(run(&["-h="]).unwrap_err().code, 1);
        assert_eq!(run(&["sub", "-h"]).unwrap_err().stdout, "SUBHELP\n");
    }

    const KINDS: Parser = Parser {
        prog: "k",
        usage: "usage: k\n",
        help: "KHELP\n",
        opts: &[
            Opt {
                names: &["--events"],
                kind: Kind::Store2,
                dest: "events",
                required: false,
            },
            Opt {
                names: &["--source"],
                kind: Kind::Choice(&["clean", "baked"]),
                dest: "source",
                required: false,
            },
            Opt {
                names: &["--third-answer", "--no-third-answer"],
                kind: Kind::BoolOptional,
                dest: "third_answer",
                required: false,
            },
        ],
        commands: &[],
    };

    fn kinds(args: &[&str]) -> Result<Namespace, Exit> {
        KINDS.parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    /// `nargs=2`, `choices=` and `BooleanOptionalAction` as CPython 3.9 parses them.
    #[test]
    fn nargs_two_choices_and_boolean_optional() {
        let ns = kinds(&["--events", "a", "b", "--source", "clean", "--no-th"]).unwrap();
        assert_eq!(
            ns.list("events"),
            Some(&["a".to_string(), "b".to_string()][..])
        );
        assert_eq!(ns.str("source"), Some("clean"));
        assert_eq!(ns.bool("third_answer"), Some(false));
        assert_eq!(
            kinds(&["--third"]).unwrap().bool("third_answer"),
            Some(true)
        );
        assert_eq!(kinds(&[]).unwrap().bool("third_answer"), None);
        let one = kinds(&["--events", "a"]).unwrap_err();
        assert!(one
            .stderr
            .ends_with("argument --events: expected 2 arguments\n"));
        let explicit = kinds(&["--events=a", "b"]).unwrap_err();
        assert!(explicit
            .stderr
            .ends_with("argument --events: expected 2 arguments\n"));
        let choice = kinds(&["--source", "cle"]).unwrap_err();
        assert!(choice.stderr.ends_with(
            "argument --source: invalid choice: 'cle' (choose from 'clean', 'baked')\n"
        ));
        let ignored = kinds(&["--third-answer=no"]).unwrap_err();
        assert!(ignored.stderr.ends_with(
            "argument --third-answer/--no-third-answer: ignored explicit argument 'no'\n"
        ));
    }

    #[test]
    fn py_float_follows_python() {
        assert_eq!(py_float(" 1_0e3 "), Some(10000.0));
        assert_eq!(py_float(".1"), Some(0.1));
        assert!(py_float("nan").is_some_and(f64::is_nan));
        assert_eq!(py_float("1__0"), None);
        assert_eq!(py_float("lots"), None);
    }
}
