//! The help pages and usage lines, as Python 3.9's argparse renders them at 80 columns.

pub const TOP_HELP: &str = r#"usage: homectl [-h] [--map MAP]
               {init,list,probe,subjects,aliases,recap,run,act,undo,restore,notify,notify-services,ring-snapshot,camera-ptz}
               ...

homectl — Home Assistant events in, verbs on subjects out.

positional arguments:
  {init,list,probe,subjects,aliases,recap,run,act,undo,restore,notify,notify-services,ring-snapshot,camera-ptz}
    subjects            every controllable subject with its live state, one
                        upstream read
    aliases             the upstream's aliases for exposed mapped subjects
                        (read-only upstream)
    recap               what happened to the mapped subjects over a window
                        (read-only)
    act                 one verb on one subject (contract 3)
    undo                put a set of subjects back; the plan is a JSON array
                        on stdin
    restore             'back on': restore what the gateway remembers turning
                        off; the memory is a JSON array on stdin
    notify              one push to the Home Assistant companion app; the
                        request is JSON on stdin
    notify-services     the upstream's notify services by name, phones first
                        (read-only)
    ring-snapshot       press each Ring device's snapshot button and wait for
                        the new frames
    camera-ptz          nudge, zoom, recenter or send to a preset one PTZ
                        camera, through Frigate

optional arguments:
  -h, --help            show this help message and exit
  --map MAP             home.json (default ~/.config/vulpine/home.json or
                        $VULPINE_HOME_FILE)
"#;

pub const TOP_USAGE: &str = r#"usage: homectl [-h] [--map MAP]
               {init,list,probe,subjects,aliases,recap,run,act,undo,restore,notify,notify-services,ring-snapshot,camera-ptz}
               ...
"#;

pub const INIT_HELP: &str = r#"usage: homectl init [-h] [--url URL] [--token-file TOKEN_FILE] [--force]
                    [--include-settings]

optional arguments:
  -h, --help            show this help message and exit
  --url URL
  --token-file TOKEN_FILE
  --force
  --include-settings    also propose settings toggles (entity category
                        config/diagnostic)
"#;

pub const INIT_USAGE: &str = r#"usage: homectl init [-h] [--url URL] [--token-file TOKEN_FILE] [--force]
                    [--include-settings]
"#;

pub const LIST_HELP: &str = r#"usage: homectl list [-h] [--compact]

optional arguments:
  -h, --help  show this help message and exit
  --compact
"#;

pub const LIST_USAGE: &str = r#"usage: homectl list [-h] [--compact]
"#;

pub const PROBE_HELP: &str = r#"usage: homectl probe [-h]

optional arguments:
  -h, --help  show this help message and exit
"#;

pub const PROBE_USAGE: &str = r#"usage: homectl probe [-h]
"#;

pub const SUBJECTS_HELP: &str = r#"usage: homectl subjects [-h] [--compact] [--no-exposed]

optional arguments:
  -h, --help    show this help message and exit
  --compact
  --no-exposed  skip the websocket ask for the upstream's own exposed flag
"#;

pub const SUBJECTS_USAGE: &str = r#"usage: homectl subjects [-h] [--compact] [--no-exposed]
"#;

pub const ALIASES_HELP: &str = r#"usage: homectl aliases [-h] [--write]

optional arguments:
  -h, --help  show this help message and exit
  --write     keep them in home-aliases.json beside the map
"#;

pub const ALIASES_USAGE: &str = r#"usage: homectl aliases [-h] [--write]
"#;

pub const RECAP_HELP: &str = r#"usage: homectl recap [-h] [--since SINCE] [--until UNTIL] [--limit LIMIT]
                     [--per-subject PER_SUBJECT] [--compact]

optional arguments:
  -h, --help            show this help message and exit
  --since SINCE         90m, 3h, 2d or an ISO time (at most 7 days back)
  --until UNTIL         the window's end (default now)
  --limit LIMIT
  --per-subject PER_SUBJECT
  --compact
"#;

pub const RECAP_USAGE: &str = r#"usage: homectl recap [-h] [--since SINCE] [--until UNTIL] [--limit LIMIT]
                     [--per-subject PER_SUBJECT] [--compact]
"#;

pub const RUN_HELP: &str = r#"usage: homectl run [-h] [--replay REPLAY]

optional arguments:
  -h, --help       show this help message and exit
  --replay REPLAY  a file of recorded events instead of the live upstream
"#;

pub const RUN_USAGE: &str = r#"usage: homectl run [-h] [--replay REPLAY]
"#;

pub const ACT_HELP: &str = r#"usage: homectl act [-h] --subject SUBJECT --verb VERB [--value VALUE]
                   [--query QUERY] [--allow-kinds ALLOW_KINDS]
                   [--confirm-subjects CONFIRM_SUBJECTS] [--settle-s SETTLE_S]
                   [--owner OWNER] [--room ROOM] [--confirmed]
                   [--confirm-code CONFIRM_CODE]

optional arguments:
  -h, --help            show this help message and exit
  --subject SUBJECT     a subject of the map (office/light), its words ('office
                        overhead'), or a plural room group ('the office
                        lights')
  --verb VERB
  --value VALUE         brightness / volume, 0-100
  --query QUERY         play_station: the station's words (at most 64
                        characters, never a URL)
  --allow-kinds ALLOW_KINDS
                        the gateway's policy: kinds that act without
                        confirmation
  --confirm-subjects CONFIRM_SUBJECTS
                        the gateway's policy: subjects refused until confirmed
  --settle-s SETTLE_S   how long to wait for the state to read back
  --owner OWNER
  --room ROOM           the room the asking frontend is in, so a bare 'the
                        lights' has one
  --confirmed           the gateway vouches the operator confirmed this exact
                        action
  --confirm-code CONFIRM_CODE
                        the confirm code the gateway redeemed for this action;
                        an unlock needs it as well as --confirmed (never
                        echoed)
"#;

pub const ACT_USAGE: &str = r#"usage: homectl act [-h] --subject SUBJECT --verb VERB [--value VALUE]
                   [--query QUERY] [--allow-kinds ALLOW_KINDS]
                   [--confirm-subjects CONFIRM_SUBJECTS] [--settle-s SETTLE_S]
                   [--owner OWNER] [--room ROOM] [--confirmed]
                   [--confirm-code CONFIRM_CODE]
"#;

pub const UNDO_HELP: &str = r#"usage: homectl undo [-h] [--label LABEL] [--allow-kinds ALLOW_KINDS]
                    [--confirm-subjects CONFIRM_SUBJECTS]
                    [--settle-s SETTLE_S] [--owner OWNER]

optional arguments:
  -h, --help            show this help message and exit
  --label LABEL         what to call this in the receipt ('office lights')
  --allow-kinds ALLOW_KINDS
                        the gateway's policy: kinds that act without
                        confirmation
  --confirm-subjects CONFIRM_SUBJECTS
  --settle-s SETTLE_S
  --owner OWNER
"#;

pub const UNDO_USAGE: &str = r#"usage: homectl undo [-h] [--label LABEL] [--allow-kinds ALLOW_KINDS]
                    [--confirm-subjects CONFIRM_SUBJECTS]
                    [--settle-s SETTLE_S] [--owner OWNER]
"#;

pub const RESTORE_HELP: &str = r#"usage: homectl restore [-h] --subject SUBJECT [--allow-kinds ALLOW_KINDS]
                       [--confirm-subjects CONFIRM_SUBJECTS]
                       [--settle-s SETTLE_S] [--owner OWNER] [--room ROOM]

optional arguments:
  -h, --help            show this help message and exit
  --subject SUBJECT     what the operator named: a room group, a zone ('the
                        downstairs lights') or one subject
  --allow-kinds ALLOW_KINDS
                        the gateway's policy: kinds that act without
                        confirmation
  --confirm-subjects CONFIRM_SUBJECTS
  --settle-s SETTLE_S
  --owner OWNER
  --room ROOM           the room the asking frontend is in, so a bare 'the
                        lights' has one
"#;

pub const RESTORE_USAGE: &str = r#"usage: homectl restore [-h] --subject SUBJECT [--allow-kinds ALLOW_KINDS]
                       [--confirm-subjects CONFIRM_SUBJECTS]
                       [--settle-s SETTLE_S] [--owner OWNER] [--room ROOM]
"#;

pub const NOTIFY_HELP: &str = r#"usage: homectl notify [-h]

optional arguments:
  -h, --help  show this help message and exit
"#;

pub const NOTIFY_USAGE: &str = r#"usage: homectl notify [-h]
"#;

pub const NOTIFY_SERVICES_HELP: &str = r#"usage: homectl notify-services [-h]

optional arguments:
  -h, --help  show this help message and exit
"#;

pub const RING_SNAPSHOT_HELP: &str = r#"usage: homectl ring-snapshot [-h] [--subjects SUBJECTS] [--wait WAIT]

optional arguments:
  -h, --help           show this help message and exit
  --subjects SUBJECTS  comma-separated Ring subjects (default: every mapped
                       Ring device)
  --wait WAIT          seconds to wait for the new snapshots (default 10)
"#;

pub const RING_SNAPSHOT_USAGE: &str = r#"usage: homectl ring-snapshot [-h] [--subjects SUBJECTS] [--wait WAIT]
"#;

pub const NOTIFY_SERVICES_USAGE: &str = r#"usage: homectl notify-services [-h]
"#;

pub const CAMERA_PTZ_HELP: &str = r#"usage: homectl camera-ptz [-h] [--subject SUBJECT]
                          [--move {up,down,left,right}] [--zoom {in,out}]
                          [--seconds SECONDS] [--preset PRESET] [--home]

optional arguments:
  -h, --help            show this help message and exit
  --subject SUBJECT     the camera's subject (the Frigate block's map row)
  --move {up,down,left,right}
                        a nudge: move this way, then stop
  --zoom {in,out}       a zoom step, for a camera whose map row says it zooms
  --seconds SECONDS     how long the nudge or zoom moves (0.1 to 2; default:
                        the camera's step_ms in the map, else 0.5)
  --preset PRESET       go to one of the camera's Frigate presets
  --home                recenter: go to the map's home preset
"#;

pub const CAMERA_PTZ_USAGE: &str = r#"usage: homectl camera-ptz [-h] [--subject SUBJECT]
                          [--move {up,down,left,right}] [--zoom {in,out}]
                          [--seconds SECONDS] [--preset PRESET] [--home]
"#;
