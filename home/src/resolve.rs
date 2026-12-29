//! The subject resolver and the room / zone groups: a spoken phrase
//! to one subject of the map, in four tiers.
//!
//! Tier 4 is ported from gazetteer-matcher 1.2.0 (https://github.com/OHF-Voice/gazetteer-matcher, Apache-2.0); changed.

use crate::home::{alias_key, kind_of, subjects, verbs_of, zones_in, FILLER_WORDS};
use crate::net::PyErr;
use crate::py::{self, dict, get, has_word, int, lower, s, slug, strip, text};
use crate::pyjson::{lossy, Value};

const KIND_HINTS: [(&str, &str); 17] = [
    ("light", "light"),
    ("lights", "light"),
    ("lamp", "light"),
    ("lamps", "light"),
    ("bulb", "light"),
    ("player", "media_player"),
    ("speaker", "media_player"),
    ("speakers", "media_player"),
    ("receiver", "media_player"),
    // A TV is the room's player in the map; the brain says "TV" / "television".
    ("tv", "media_player"),
    ("television", "media_player"),
    ("switch", "switch"),
    ("plug", "switch"),
    ("outlet", "switch"),
    ("socket", "switch"),
    ("scene", "scene"),
    ("camera", "camera"),
];

const PLURAL_KIND_HINTS: [(&str, &str); 9] = [
    ("lights", "light"),
    ("lamps", "light"),
    ("bulbs", "light"),
    ("players", "media_player"),
    ("speakers", "media_player"),
    ("plugs", "switch"),
    ("outlets", "switch"),
    ("sockets", "switch"),
    ("switches", "switch"),
];

fn hint(table: &[(&str, &'static str)], word: &str) -> Option<&'static str> {
    table.iter().find(|(w, _)| *w == word).map(|(_, k)| *k)
}

/// `RESOLVER_TIERS[matched]`.
pub fn tier_of(matched: &str) -> i64 {
    match matched {
        "exact" | "alias" | "room_thing" => 1,
        "all_words" | "verb_narrowed" | "group" => 2,
        "kind_narrowed" | "kind_dropped_unknown" => 3,
        _ => 4,
    }
}

/// `resolver_of(matched)`.
pub fn resolver_of(matched: Option<&str>) -> Value {
    match matched {
        None => Value::Null,
        Some(m) => dict(vec![("tier", int(tier_of(m))), ("matched", s(m))]),
    }
}

/// `key = text.strip().lower().replace("_", "-")`.
fn key_of(raw: &str) -> String {
    lower(&strip(raw)).replace('_', "-")
}

/// `re.split(r"[\s/-]+", key)` (a hyphen splits like a space, "living-room TV" is three words) without the empty strings and the filler words in `drop`, each spoken number word
/// folded to its digits ([`fold_number`]).
fn words_of(key: &str, drop: &[&str]) -> Vec<String> {
    py::split_runs(key, |c| py::is_space(c) || c == '/' || c == '-')
        .into_iter()
        .filter(|w| !w.is_empty() && !drop.contains(&w.as_str()))
        .map(|w| fold_number(&w))
        .collect()
}

/// The number words a subject's twins are told apart by. STT writes "desk lamp
/// one" where the map says `study/desk-lamp-1`, so both sides fold a number word to its digits before they
/// are compared.
const NUMBER_WORDS: [&str; 11] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
];

fn fold_number(word: &str) -> String {
    NUMBER_WORDS
        .iter()
        .position(|w| *w == word)
        .map_or_else(|| word.to_string(), |n| n.to_string())
}

/// A subject id (or a room) with its number words folded, as [`words_of`] folds what was heard.
fn fold_subject(subject: &str) -> String {
    subject
        .split('/')
        .map(|part| {
            part.split('-')
                .map(fold_number)
                .collect::<Vec<_>>()
                .join("-")
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn haystack(subject: &str, spec: &Value) -> Result<String, PyErr> {
    let label = py::get_or(spec, "label", s(""))?;
    let hay = format!(
        "{} {}",
        subject.replace(['/', '-'], " "),
        slug(&text(&label)).replace('-', " ")
    );
    Ok(hay
        .split(' ')
        .map(fold_number)
        .collect::<Vec<_>>()
        .join(" "))
}

fn all_words(hay: &str, words: &[String]) -> bool {
    words.iter().all(|w| has_word(hay, w))
}

/// Words a brain says for the same fixture. "overhead living room lights" means
/// what the map names ceiling downlights; each word of a class matches a name holding any word of it.
const THING_SYNONYMS: [&[&str]; 1] = [&[
    "overhead",
    "ceiling",
    "downlight",
    "downlights",
    "recessed",
    "spotlight",
    "spotlights",
]];

/// [`has_word`], or a word of the same [`THING_SYNONYMS`] class.
fn has_thing_word(hay: &str, word: &str) -> bool {
    has_word(hay, word)
        || THING_SYNONYMS
            .iter()
            .filter(|class| class.contains(&word))
            .any(|class| class.iter().any(|w| has_word(hay, w)))
}

fn narrow_by_verb(
    home: &Value,
    hits: &[String],
    verb: Option<&str>,
) -> Result<Option<String>, PyErr> {
    let Some(verb) = verb.filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let mut takers = Vec::new();
    for subject in hits {
        let spec = crate::home::subject_spec(home, subject).unwrap_or(Value::Null);
        if verbs_of(&kind_of(&spec)?).contains(&verb) {
            takers.push(subject.clone());
        }
    }
    Ok(if takers.len() == 1 {
        takers.pop()
    } else {
        None
    })
}

/// Tiers 1-3: (subject, candidates, matched, kinds heard, the words tier 4 needs).
pub struct Words {
    pub subject: Option<String>,
    pub candidates: Vec<String>,
    pub matched: Option<&'static str>,
    pub kinds: Vec<&'static str>,
    pub words: Option<Vec<String>>,
}

fn settled(
    subject: Option<String>,
    candidates: Vec<String>,
    matched: Option<&'static str>,
    kinds: Vec<&'static str>,
) -> Words {
    Words {
        subject,
        candidates,
        matched,
        kinds,
        words: None,
    }
}

fn aliases_of(spec: &Value) -> Result<Vec<String>, PyErr> {
    let raw = get(spec, "aliases")?.cloned().unwrap_or(Value::Null);
    if !raw.truthy() {
        return Ok(Vec::new());
    }
    Ok(py::iter(&raw)?
        .iter()
        .filter_map(|a| match a {
            Value::Str(t) => Some(lossy(t)),
            _ => None,
        })
        .collect())
}

pub fn resolve_words(home: &Value, raw: &str, verb: Option<&str>) -> Result<Words, PyErr> {
    let key = key_of(raw);
    let all = subjects(home);
    if all.iter().any(|(sub, _)| *sub == key) {
        return Ok(settled(Some(key), Vec::new(), Some("exact"), Vec::new()));
    }
    let spoken = alias_key(raw);
    if !spoken.is_empty() {
        let mut owners = Vec::new();
        for (sub, spec) in &all {
            if aliases_of(spec)?.iter().any(|a| alias_key(a) == spoken) {
                owners.push(sub.clone());
            }
        }
        if owners.len() == 1 {
            return Ok(settled(owners.pop(), Vec::new(), Some("alias"), Vec::new()));
        }
    }
    let words = words_of(&key, &FILLER_WORDS);
    if words.is_empty() {
        return Ok(settled(None, Vec::new(), None, Vec::new()));
    }
    for split in 1..words.len() {
        let candidate = format!("{}/{}", words[..split].join("-"), words[split..].join("-"));
        if let Some((sub, _)) = all.iter().find(|(sub, _)| fold_subject(sub) == candidate) {
            return Ok(settled(
                Some(sub.clone()),
                Vec::new(),
                Some("room_thing"),
                Vec::new(),
            ));
        }
    }
    let mut stacks = Vec::new();
    for (sub, spec) in &all {
        stacks.push((sub.clone(), haystack(sub, spec)?, kind_of(spec)?));
    }
    let hits: Vec<String> = stacks
        .iter()
        .filter(|(_, h, _)| all_words(h, &words))
        .map(|(sub, _, _)| sub.clone())
        .collect();
    if hits.len() == 1 {
        return Ok(settled(
            hits.into_iter().next(),
            Vec::new(),
            Some("all_words"),
            Vec::new(),
        ));
    }
    if !hits.is_empty() {
        if let Some(n) = narrow_by_verb(home, &hits, verb)? {
            return Ok(settled(
                Some(n),
                Vec::new(),
                Some("verb_narrowed"),
                Vec::new(),
            ));
        }
        let mut sorted = hits;
        sorted.sort();
        return Ok(settled(None, sorted, None, Vec::new()));
    }
    let mut kinds: Vec<&'static str> = Vec::new();
    for w in &words {
        if let Some(k) = hint(&KIND_HINTS, w) {
            if !kinds.contains(&k) {
                kinds.push(k);
            }
        }
    }
    let thing_words: Vec<String> = words
        .iter()
        .filter(|w| hint(&KIND_HINTS, w).is_none())
        .cloned()
        .collect();
    if !kinds.is_empty() && !thing_words.is_empty() {
        let hits: Vec<String> = stacks
            .iter()
            .filter(|(_, h, k)| kinds.contains(&k.as_str()) && all_words(h, &thing_words))
            .map(|(sub, _, _)| sub.clone())
            .collect();
        if hits.len() == 1 {
            return Ok(settled(
                hits.into_iter().next(),
                Vec::new(),
                Some("kind_narrowed"),
                kinds,
            ));
        }
        if !hits.is_empty() {
            if let Some(n) = narrow_by_verb(home, &hits, verb)? {
                return Ok(settled(Some(n), Vec::new(), Some("verb_narrowed"), kinds));
            }
            let mut sorted = hits;
            sorted.sort();
            return Ok(settled(None, sorted, None, kinds));
        }
    }
    // A brand or model word no subject in the map carries ("Samsung TV") is dropped once a kind and at least one
    // known word narrow the phrase to one subject.
    if !kinds.is_empty() {
        let known: Vec<String> = thing_words
            .iter()
            .filter(|w| stacks.iter().any(|(_, h, _)| has_word(h, w)))
            .cloned()
            .collect();
        if !known.is_empty() && known.len() < thing_words.len() {
            let hits: Vec<String> = stacks
                .iter()
                .filter(|(_, h, k)| kinds.contains(&k.as_str()) && all_words(h, &known))
                .map(|(sub, _, _)| sub.clone())
                .collect();
            let one = if hits.len() == 1 {
                hits.into_iter().next()
            } else {
                narrow_by_verb(home, &hits, verb)?
            };
            if let Some(one) = one {
                return Ok(settled(
                    Some(one),
                    Vec::new(),
                    Some("kind_dropped_unknown"),
                    kinds,
                ));
            }
        }
    }
    let probe = if thing_words.is_empty() {
        &words
    } else {
        &thing_words
    };
    let mut scored: Vec<(usize, String)> = Vec::new();
    for (sub, h, k) in &stacks {
        if !kinds.is_empty() && !kinds.contains(&k.as_str()) {
            continue;
        }
        let count = probe.iter().filter(|w| has_word(h, w)).count();
        if count > 0 {
            scored.push((count, sub.clone()));
        }
    }
    if scored.is_empty() {
        return Ok(Words {
            subject: None,
            candidates: Vec::new(),
            matched: None,
            kinds,
            words: Some(words),
        });
    }
    let best = scored.iter().map(|(c, _)| *c).max().unwrap_or(0);
    let mut out: Vec<String> = scored
        .into_iter()
        .filter(|(c, _)| *c == best)
        .map(|(_, sub)| sub)
        .collect();
    out.sort();
    Ok(Words {
        subject: None,
        candidates: out,
        matched: None,
        kinds,
        words: Some(words),
    })
}

// ---------------------------------------------------------------- tier 4

fn normalize(raw: &str) -> String {
    let folded = strip(&py::casefold(raw));
    py::split_runs(&folded, py::is_space).join(" ")
}

/// The optimal-string-alignment distance over code points.
pub fn damerau_levenshtein(a: &[char], b: &[char]) -> usize {
    let rows = a.len() + 1;
    let cols = b.len() + 1;
    let mut d = vec![vec![0usize; cols]; rows];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..rows {
        for j in 1..cols {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            d[i][j] = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                d[i][j] = d[i][j].min(d[i - 2][j - 2] + 1);
            }
        }
    }
    d[rows - 1][cols - 1]
}

pub fn fuzzy_ratio(a: &str, b: &str) -> f64 {
    let a: Vec<char> = normalize(a).chars().collect();
    let b: Vec<char> = normalize(b).chars().collect();
    let denom = a.len().max(b.len()).max(1);
    (1.0 - damerau_levenshtein(&a, &b) as f64 / denom as f64).max(0.0)
}

fn fuzzy_names(subject: &str, spec: &Value) -> Result<Vec<String>, PyErr> {
    let mut names = vec![subject.replace(['/', '-'], " ")];
    let add = |n: String, names: &mut Vec<String>| {
        if !names.contains(&n) {
            names.push(n);
        }
    };
    if let Some((_, thing)) = subject.split_once('/') {
        add(thing.replace('-', " "), &mut names);
    }
    let label = strip(&text(&py::get_or(spec, "label", s(""))?));
    if !label.is_empty() {
        add(slug(&label).replace('-', " "), &mut names);
    }
    for alias in aliases_of(spec)? {
        let k = alias_key(&alias);
        if !k.is_empty() {
            add(k, &mut names);
        }
    }
    // The names fold their number words as the heard words do ("lamp one" meets "lamp 1").
    let mut names: Vec<String> = names
        .into_iter()
        .filter(|n| !n.is_empty())
        .map(|n| n.split(' ').map(fold_number).collect::<Vec<_>>().join(" "))
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Tier 4's row: `{query, pick, ratio, margin, candidates}`.
pub struct Fuzzy {
    pub query: String,
    pub pick: Option<String>,
    pub ratio: f64,
    pub margin: f64,
    pub candidates: Vec<String>,
}

impl Fuzzy {
    /// `{k: fuzzy[k] for k in ("query", "pick", "ratio", "margin")}`.
    pub fn trace(&self) -> Value {
        dict(vec![
            ("query", s(&self.query)),
            ("pick", py::opt_s(self.pick.as_deref())),
            ("ratio", Value::Float(self.ratio)),
            ("margin", Value::Float(self.margin)),
        ])
    }
}

pub fn fuzzy_subject(
    home: &Value,
    words: &[String],
    kinds: &[&str],
) -> Result<Option<Fuzzy>, PyErr> {
    let query = words.join(" ");
    if query.is_empty() {
        return Ok(None);
    }
    let mut scores: Vec<(f64, String)> = Vec::new();
    for (subject, spec) in subjects(home) {
        let kind = kind_of(&spec)?;
        if kind == "lock" || verbs_of(&kind).is_empty() {
            continue;
        }
        if !kinds.is_empty() && !kinds.contains(&kind.as_str()) {
            continue;
        }
        let best = fuzzy_names(&subject, &spec)?
            .iter()
            .map(|n| fuzzy_ratio(&query, n))
            .fold(f64::NEG_INFINITY, f64::max);
        scores.push((best, subject));
    }
    if scores.is_empty() {
        return Ok(None);
    }
    scores.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    let (top, pick) = scores[0].clone();
    if top < 0.76 {
        return Ok(None);
    }
    let runner_up = scores.get(1).map_or(0.0, |r| r.0);
    let mut near: Vec<String> = scores
        .iter()
        .filter(|(score, _)| top - score < 0.06 - 1e-9)
        .map(|(_, sub)| sub.clone())
        .collect();
    near.sort();
    let ambiguous = near.len() > 1;
    Ok(Some(Fuzzy {
        query,
        pick: (!ambiguous).then_some(pick),
        ratio: py::py_round_n(top, 4),
        margin: py::py_round_n(top - runner_up, 4),
        candidates: if ambiguous { near } else { Vec::new() },
    }))
}

/// How many closest subjects a total miss lists.
const CLOSEST_MAX: usize = 6;

/// The subjects nearest a phrase nothing matched, so the refusal always has a list the brain can retry from:
/// the kind the words name (a TV is a player) and the verb asked for, ranked by the words they share and by name similarity, then by id.
/// Locks are never offered (tier 4 never matches one either).
fn closest_subjects(
    home: &Value,
    words: &[String],
    kinds: &[&str],
    verb: Option<&str>,
    limit: usize,
) -> Result<Vec<String>, PyErr> {
    let query = words.join(" ");
    let mut scored: Vec<(f64, String)> = Vec::new();
    for (subject, spec) in subjects(home) {
        let kind = kind_of(&spec)?;
        if kind == "lock" || verbs_of(&kind).is_empty() {
            continue;
        }
        if !kinds.is_empty() && !kinds.contains(&kind.as_str()) {
            continue;
        }
        // With no kind named, a subject that cannot take the verb is no use to a retry ("status" is a read: every
        // kind answers). A kind the words name stands even when the verb is wrong for it ("TV off"): the act says so.
        if let Some(verb) = verb.filter(|v| kinds.is_empty() && !v.is_empty() && *v != "status") {
            if !verbs_of(&kind).contains(&verb) {
                continue;
            }
        }
        let hay = haystack(&subject, &spec)?;
        let shared = words.iter().filter(|w| has_word(&hay, w)).count() as f64;
        let similar = fuzzy_names(&subject, &spec)?
            .iter()
            .map(|n| fuzzy_ratio(&query, n))
            .fold(0.0, f64::max);
        scored.push((shared + similar, subject));
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1.cmp(&b.1))
    });
    scored.truncate(limit);
    let mut out: Vec<String> = scored.into_iter().map(|(_, sub)| sub).collect();
    out.sort();
    Ok(out)
}

/// (subject, candidates, matched, tier 4's row).
pub type Resolved = (
    Option<String>,
    Vec<String>,
    Option<&'static str>,
    Option<Fuzzy>,
);

/// `resolve_subject_full(home, text, verb)`: (subject, candidates, matched, tier 4's row).
pub fn resolve_subject_full(
    home: &Value,
    raw: &str,
    verb: Option<&str>,
) -> Result<Resolved, PyErr> {
    let w = resolve_words(home, raw, verb)?;
    let words = match (&w.subject, &w.words) {
        (None, Some(words)) if crate::home::flag_on(home, "fuzzy_tier") => words.clone(),
        _ => return Ok((w.subject, w.candidates, w.matched, None)),
    };
    let Some(fuzzy) = fuzzy_subject(home, &words, &w.kinds)? else {
        let candidates = if w.candidates.is_empty() {
            closest_subjects(home, &words, &w.kinds, verb, CLOSEST_MAX)?
        } else {
            w.candidates
        };
        return Ok((w.subject, candidates, w.matched, None));
    };
    if let Some(pick) = fuzzy.pick.clone() {
        return Ok((Some(pick), Vec::new(), Some("fuzzy"), Some(fuzzy)));
    }
    let candidates = fuzzy.candidates.clone();
    Ok((None, candidates, None, Some(fuzzy)))
}

// ---------------------------------------------------------------- groups

/// `rooms_in(home)`: every room a subject names, longest first.
pub fn rooms_in(home: &Value) -> Vec<String> {
    let mut rooms: Vec<String> = Vec::new();
    for (subject, _) in subjects(home) {
        if let Some((room, _)) = subject.split_once('/') {
            if !rooms.iter().any(|r| r == room) {
                rooms.push(room.to_string());
            }
        }
    }
    rooms.sort_by(|a, b| {
        let la = a.split('-').count();
        let lb = b.split('-').count();
        lb.cmp(&la).then_with(|| a.cmp(b))
    });
    rooms
}

/// (label, kind, subjects).
pub type Group = (Option<String>, Option<&'static str>, Vec<String>);

/// `resolve_group(home, text, default_room)`: (label, kind, subjects), the subjects empty when it is no group.
pub fn resolve_group(home: &Value, raw: &str, default_room: Option<&str>) -> Result<Group, PyErr> {
    let none = Ok((None, None, Vec::new()));
    let key = key_of(raw);
    let mut drop: Vec<&str> = FILLER_WORDS.to_vec();
    drop.extend(["all", "every"]);
    let words = words_of(&key, &drop);
    let mut plurals: Vec<&'static str> = Vec::new();
    for w in &words {
        if let Some(k) = hint(&PLURAL_KIND_HINTS, w) {
            if !plurals.contains(&k) {
                plurals.push(k);
            }
        }
    }
    if plurals.len() != 1 {
        return none;
    }
    let kind = plurals[0];
    let room_words: Vec<&String> = words
        .iter()
        .filter(|w| hint(&PLURAL_KIND_HINTS, w).is_none())
        .collect();
    let plural_word = words
        .iter()
        .find(|w| hint(&PLURAL_KIND_HINTS, w).is_some())
        .cloned()
        .unwrap_or_default();
    let (room, rooms) = if !room_words.is_empty() {
        match named_rooms(home, &room_words)? {
            Some(named) => named,
            None => return thing_group(home, &room_words, kind, &plural_word, default_room),
        }
    } else if let Some(default) = default_room.filter(|d| !d.is_empty()) {
        let room = lower(&strip(default)).replace(['_', ' '], "-");
        (room.clone(), vec![room])
    } else {
        return none;
    };
    let mut members: Vec<String> = Vec::new();
    for (subject, spec) in subjects(home) {
        let head = subject.split('/').next().unwrap_or("").to_string();
        if rooms.contains(&head) && kind_of(&spec)? == kind {
            members.push(subject);
        }
    }
    members.sort();
    if members.is_empty() {
        return none;
    }
    Ok((
        Some(format!("{} {plural_word}", room.replace('-', " "))),
        Some(kind),
        members,
    ))
}

/// A plural group phrase that names no room, in a house where more than one room holds a match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roomless {
    /// The plural word heard ("lights"), for the refusal's words.
    pub plural_word: String,
    /// The kind it names (`light`, `media_player`, `switch`).
    pub kind: &'static str,
    /// The rooms (subject heads, sorted) holding a match.
    pub rooms: Vec<String>,
}

/// Words that say "everywhere" on purpose: "all the lights" is an ask for all of them, not a missing room.
const EVERYWHERE_WORDS: [&str; 7] = [
    "all",
    "every",
    "everything",
    "everywhere",
    "whole",
    "entire",
    "house",
];

/// A model asked to "turn off the lights" with no room named may turn off every light in the house,
/// and instructions alone did not stop it. The executor decides instead: a plural group
/// phrase with no room named, no presence room (`default_room`), no explicit "all"/"every", and matches in two or more
/// rooms is [`Roomless`], and the caller refuses with the room names and acts on nothing. One room holding the match
/// (a single-room home), a named room, an explicit all and a known presence room are all left as they were (None).
pub fn roomless_plural(
    home: &Value,
    raw: &str,
    default_room: Option<&str>,
) -> Result<Option<Roomless>, PyErr> {
    if default_room.is_some_and(|d| !strip(d).is_empty()) {
        return Ok(None);
    }
    let key = key_of(raw);
    let heard = words_of(&key, &[]);
    if heard.iter().any(|w| EVERYWHERE_WORDS.contains(&w.as_str())) {
        return Ok(None);
    }
    let words = words_of(&key, &FILLER_WORDS);
    let plurals: Vec<&String> = words
        .iter()
        .filter(|w| hint(&PLURAL_KIND_HINTS, w).is_some())
        .collect();
    if plurals.len() != 1 {
        return Ok(None);
    }
    let plural_word = plurals[0].clone();
    let Some(kind) = hint(&PLURAL_KIND_HINTS, &plural_word) else {
        return Ok(None);
    };
    let things: Vec<&String> = words
        .iter()
        .filter(|w| hint(&PLURAL_KIND_HINTS, w).is_none())
        .collect();
    // A room or zone named anywhere in the words is no missing room; resolve_group owns that case.
    if !things.is_empty()
        && (named_rooms(home, &things)?.is_some() || room_span(home, &things)?.is_some())
    {
        return Ok(None);
    }
    let mut rooms: Vec<String> = Vec::new();
    for (subject, spec) in subjects(home) {
        let Some((head, _)) = subject.split_once('/') else {
            continue;
        };
        if kind_of(&spec)? != kind || rooms.iter().any(|r| r == head) {
            continue;
        }
        let hay = haystack(&subject, &spec)?;
        if things.iter().all(|w| has_thing_word(&hay, w)) {
            rooms.push(head.to_string());
        }
    }
    rooms.sort();
    if rooms.len() < 2 {
        return Ok(None);
    }
    Ok(Some(Roomless {
        plural_word,
        kind,
        rooms,
    }))
}

/// The room or zone `words` name, as (the room or zone, its rooms); None when they name neither.
fn named_rooms(home: &Value, words: &[&String]) -> Result<Option<(String, Vec<String>)>, PyErr> {
    let name = words
        .iter()
        .map(|w| w.as_str())
        .collect::<Vec<_>>()
        .join("-");
    if let Some(room) = rooms_in(home).into_iter().find(|r| fold_subject(r) == name) {
        return Ok(Some((room.clone(), vec![room])));
    }
    // A zone's name is folded as the heard words are ("floor one" is `floor-1` on both sides).
    Ok(zones_in(home)?
        .into_iter()
        .find(|(z, _)| fold_subject(z) == name))
}

/// The longest run of `words` that names a room or zone, wherever it sits, as (the room or zone,
/// its rooms), its start and its end. Not only a leading run: "overhead living room lights" names the
/// room too. A run that leaves no word out is [`named_rooms`]'s own case and is skipped.
/// A named room or zone (its name, its rooms) and the start and end of the words that named it.
type RoomSpan = ((String, Vec<String>), usize, usize);

fn room_span(home: &Value, words: &[&String]) -> Result<Option<RoomSpan>, PyErr> {
    for len in (1..words.len()).rev() {
        for start in 0..=words.len() - len {
            if let Some(named) = named_rooms(home, &words[start..start + len])? {
                return Ok(Some((named, start, start + len)));
            }
        }
    }
    Ok(None)
}

/// When the words name a room and a kind and the map has no subject of that kind in that room, the
/// room and the kind, so an unknown_subject refusal can say the thing is not mapped there instead of
/// offering another room's. None when no room or no kind is named, or the room has one.
pub fn unmapped_kind_in_room(
    home: &Value,
    raw: &str,
) -> Result<Option<(String, &'static str)>, PyErr> {
    let words = words_of(&key_of(raw), &FILLER_WORDS);
    let kind = words.iter().find_map(|w| hint(&KIND_HINTS, w));
    let Some(kind) = kind else { return Ok(None) };
    let rest: Vec<&String> = words
        .iter()
        .filter(|w| hint(&KIND_HINTS, w).is_none())
        .collect();
    if rest.is_empty() {
        return Ok(None);
    }
    let named = match named_rooms(home, &rest)? {
        Some(named) => Some(named),
        None => room_span(home, &rest)?.map(|(named, _, _)| named),
    };
    let Some((room, rooms)) = named else {
        return Ok(None);
    };
    for (subject, spec) in subjects(home) {
        let head = subject.split('/').next().unwrap_or("");
        if rooms.iter().any(|r| r == head) && kind_of(&spec)? == kind {
            return Ok(None);
        }
    }
    Ok(Some((room, kind)))
}

/// [`unmapped_kind_in_room`] as the words an unknown_subject refusal appends (empty when it is
/// None), so the brain does not offer another room's thing or call it broken.
pub fn unmapped_note(home: &Value, raw: &str) -> Result<String, PyErr> {
    Ok(match unmapped_kind_in_room(home, raw)? {
        Some((room, kind)) => format!(
            ": the home map has no {} in {room}; it may exist in Home Assistant but is not mapped",
            kind.replace('_', " ")
        ),
        None => String::new(),
    })
}

/// A plural with thing words that are not a room ("office behind monitor switches"): the
/// subjects, in the room the leading words name, whose name or label has every thing word. With no room named the
/// asking frontend's room is the place, never the whole house; with no room at all it is no group, and the subject
/// resolver asks which one. The plural's kind narrows them. One way only: when no switch
/// matches, a switch / plug / outlet word may take subjects mapped as lights;
/// a light word never takes a switch, so "counter lights" cannot reach a fridge plug. A group is two or more: one
/// match is left to the subject resolver, so its tiers and receipts stand.
fn thing_group(
    home: &Value,
    words: &[&String],
    kind: &'static str,
    plural_word: &str,
    default_room: Option<&str>,
) -> Result<Group, PyErr> {
    let none = Ok((None, None, Vec::new()));
    let (room, rooms, things): (String, Vec<String>, Vec<&String>) = match room_span(home, words)? {
        Some(((room, rooms), start, end)) => {
            let things = words[..start]
                .iter()
                .chain(&words[end..])
                .copied()
                .collect();
            (room, rooms, things)
        }
        None => match default_room.filter(|d| !d.is_empty()) {
            Some(default) => {
                let room = lower(&strip(default)).replace(['_', ' '], "-");
                (room.clone(), vec![room], words.to_vec())
            }
            None => return none,
        },
    };
    let mut matched: Vec<(String, String)> = Vec::new();
    for (subject, spec) in subjects(home) {
        let head = subject.split('/').next().unwrap_or("");
        if !rooms.iter().any(|r| r == head) {
            continue;
        }
        let hay = haystack(&subject, &spec)?;
        if things.iter().all(|w| has_thing_word(&hay, w)) {
            matched.push((subject, kind_of(&spec)?));
        }
    }
    let of_kind = |kinds: &[&str]| -> Vec<String> {
        matched
            .iter()
            .filter(|(_, k)| kinds.contains(&k.as_str()))
            .map(|(subject, _)| subject.clone())
            .collect()
    };
    let (mut members, members_kind) = match of_kind(&[kind]) {
        found if found.is_empty() && kind == "switch" => (of_kind(&["light"]), "light"),
        found => (found, kind),
    };
    members.sort();
    if members.len() < 2 {
        return none;
    }
    let mut label = vec![room.replace('-', " ")];
    label.extend(things.iter().map(|w| w.to_string()));
    label.push(plural_word.to_string());
    // The receipt's kind is the members' kind.
    Ok((Some(label.join(" ")), Some(members_kind), members))
}
