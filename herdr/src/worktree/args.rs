use crate::pyjson;

#[derive(Debug)]
pub(crate) enum Verb {
    Preflight,
    Prepare,
    List,
    Remove,
    Collect,
}

impl Verb {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "preflight" => Some(Self::Preflight),
            "prepare" => Some(Self::Prepare),
            "list" => Some(Self::List),
            "remove" => Some(Self::Remove),
            "collect" => Some(Self::Collect),
            _ => None,
        }
    }
}

pub(crate) struct Args {
    pub verb: Verb,
    pub root: String,
    pub name: Option<String>,
    pub base: String,
    pub repo: Option<String>,
}

const OPTIONS: [&str; 6] = ["-h", "--help", "--root", "--name", "--base", "--repo"];

fn negative_number(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let digit = |c: char| pyjson::is_decimal(u32::from(c));
    if !rest.is_empty() && rest.chars().all(digit) {
        return true;
    }
    rest.split_once('.')
        .is_some_and(|(a, b)| a.chars().all(digit) && !b.is_empty() && b.chars().all(digit))
}

enum Kind {
    Positional,
    Unknown,
    Known(&'static str, Option<String>),
    Ambiguous(Vec<&'static str>),
}

fn classify(arg: &str) -> Kind {
    if !arg.starts_with('-') || arg == "-" {
        return Kind::Positional;
    }
    if let Some(n) = OPTIONS.iter().find(|n| **n == arg) {
        return Kind::Known(n, None);
    }
    if let Some((flag, value)) = arg.split_once('=') {
        if let Some(n) = OPTIONS.iter().find(|n| **n == flag) {
            return Kind::Known(n, Some(value.to_string()));
        }
    }
    let hits: Vec<(&'static str, Option<String>)> = if arg.starts_with("--") {
        let (prefix, explicit) = match arg.split_once('=') {
            Some((p, v)) => (p, Some(v.to_string())),
            None => (arg, None),
        };
        OPTIONS
            .iter()
            .filter(|n| n.starts_with(prefix))
            .map(|n| (*n, explicit.clone()))
            .collect()
    } else {
        let short = arg.get(..2).unwrap_or(arg);
        let rest = arg.get(2..).unwrap_or("");
        OPTIONS
            .iter()
            .filter_map(|n| {
                if *n == short {
                    Some((*n, Some(rest.to_string())))
                } else if n.starts_with(arg) {
                    Some((*n, None))
                } else {
                    None
                }
            })
            .collect()
    };
    match hits.as_slice() {
        [(n, explicit)] => return Kind::Known(n, explicit.clone()),
        [] => {}
        many => return Kind::Ambiguous(many.iter().map(|(n, _)| *n).collect()),
    }
    if negative_number(arg) || arg.contains(' ') {
        return Kind::Positional;
    }
    Kind::Unknown
}

pub(crate) fn parse_args(args: &[String]) -> Result<Args, crate::Usage> {
    let mut root: Option<String> = None;
    let mut name: Option<String> = None;
    let mut base = "HEAD".to_string();
    let mut repo: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut extras: Vec<String> = Vec::new();
    let mut i = 0;
    let mut only_positionals = false;

    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        if !only_positionals && arg == "--" {
            only_positionals = true;
            continue;
        }
        if only_positionals {
            positionals.push(arg.to_string());
            continue;
        }
        let (flag, explicit) = match classify(arg) {
            Kind::Positional => {
                positionals.push(arg.to_string());
                continue;
            }
            Kind::Unknown => {
                extras.push(arg.to_string());
                continue;
            }
            Kind::Ambiguous(list) => {
                return Err(crate::Usage(format!(
                    "ambiguous option: {arg} could match {}",
                    list.join(", ")
                )));
            }
            Kind::Known(n, e) => (n, e),
        };
        if flag == "-h" || flag == "--help" {
            if let Some(e) = explicit {
                return Err(crate::Usage(format!(
                    "argument {flag}: ignored explicit argument {}",
                    pyjson::repr_str(&e)
                )));
            }
            return Err(crate::Usage(String::new()));
        }
        let value = match explicit {
            Some(v) => v,
            None => match args.get(i) {
                Some(next) if next != "--" && matches!(classify(next), Kind::Positional) => {
                    i += 1;
                    next.clone()
                }
                _ => {
                    return Err(crate::Usage(format!(
                        "argument {flag}: expected one argument"
                    )))
                }
            },
        };
        match flag {
            "--root" => root = Some(value),
            "--name" => name = Some(value),
            "--base" => base = value,
            "--repo" => repo = Some(value),
            _ => {}
        }
    }

    let mut pos_iter = positionals.into_iter();
    let Some(verb_raw) = pos_iter.next() else {
        return Err(crate::Usage(
            "the following arguments are required: verb".to_string(),
        ));
    };
    let Some(verb) = Verb::parse(&verb_raw) else {
        return Err(crate::Usage(format!(
            "argument verb: invalid choice: {} (choose from 'preflight', 'prepare', 'list', 'remove', 'collect')",
            pyjson::repr_str(&verb_raw)
        )));
    };
    extras.extend(pos_iter);
    let Some(root) = root else {
        return Err(crate::Usage(
            "the following arguments are required: --root".to_string(),
        ));
    };
    if !extras.is_empty() {
        return Err(crate::Usage(format!(
            "unrecognized arguments: {}",
            extras.join(" ")
        )));
    }
    Ok(Args {
        verb,
        root,
        name,
        base,
        repo,
    })
}
