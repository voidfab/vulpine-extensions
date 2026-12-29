//! argparse 3.9's text for roomctl's parsers (80 columns), wrapped by its
//! rules.

pub const TOP_HELP: &str = r##"usage: roomctl [-h] {init,list,probe,discover,pause,resume,speak,play} ...

roomctl — one interface for "make this room say / play something".

One rooms file is the single source of truth for every room target. `speak`
needs the text to speech server its `tts` block names.

    roomctl init                      # write an empty rooms file to fill in
    roomctl list                      # rooms, drivers, entities
    roomctl probe --room office       # driver reachability + current state
    roomctl speak --room living-room --text "Dinner is ready."
    roomctl play  --room office --wav /path/clip.wav

Every command prints ONE JSON receipt (also appended to
~/.local/state/vulpine/room-speaker/receipts.jsonl). Exit 0 = played and acked
(ack source named: `state_transition`, `clip_status`, `cli_exit`, or
`fetch_complete_plus_audible_estimate`); 1 = played but no ack; 2 = usage /
unknown room; 3 = render or driver failure.

Rooms file (`~/.config/vulpine/rooms.json`, or $VULPINE_ROOMS_FILE):

    {
      "tts": {"server": "http://127.0.0.1:28850", "voice": "default"},
      "url_server": {"bind": "192.0.2.64", "port": 8861, "ttl_s": 60},
      "aliases": {"lounge": "living-room", "den": "office"},
      "targets": {
        "living-room": {"driver": "sonos_clip", "host": "192.0.2.212", "volume": 25, "stream": true,
                        "label": "Living room Sonos Arc SL"},
        "kitchen":     {"driver": "ha", "entity": "media_player.kitchen",
                        "mode": "announce", "volume": 25},
        "office":      {"driver": "upnp", "host": "192.0.2.63", "port": 49154,
                        "desc_path": "/MediaRenderer/desc.xml", "volume": 25},
        "porch":       {"driver": "cli", "command": ["/usr/local/bin/say-here", "{url}"],
                        "ack": "exit"},
        "kitchen-echo": {"driver": "alexa", "entity": "media_player.kitchen_echo",
                         "mode": "tts", "label": "Kitchen Echo (speaks in Alexa's voice)"}
      }
    }

Refused, whatever the row says; the names are fixed in the code and no setting
lifts them: any row whose room, entity, notify service or label contains
`garage_door` or `garage-door` (the house this was written for has a garage
switch that shows up as a speaker), and any group: `"group": true` or a name containing
`everywhere`. Refusal errors name the room only, never an entity id.

Hermetic mode (for tests): `VULPINE_ROOMCTL_FIXED_TIME_MS`
freezes the clock (`ts` reads it; the monotonic clock starts there and moves only
by roomctl's own sleeps and socket timeouts), `VULPINE_ROOMCTL_FIXED_TOKEN` is
every playback id and temp-file token, and `VULPINE_ROOMCTL_SSDP_ADDR`
(`host:port`) is where `discover` sends its M-SEARCH.

Drivers (each is a class below; adding one = one class + one name):
  ha          Home Assistant `media_player.play_media`. mode `announce`
              (Sonos overlay clip; HA state never moves, ack estimated) or
              `replace` (source swap; volume set/restore; ack = HA state
              playing -> idle). Token from $HA_LONG_LIVED_TOKEN or
              ~/.config/vulpine/room-speaker.env.
  alexa       Amazon Echo through HA's Alexa Media Player: the TEXT goes to
              `notify.alexa_media_<entity slug>` (or the row's `notify`) with
              data.type `tts` or `announce` (chime first). The Echo speaks in
              ALEXA's voice, not your TTS voice: receipts say `voice: "alexa"`.
              No render, no URL; `play --wav` is refused. Ack is estimated
              (`lead_ms` 1500 + `ms_per_char` 70 per character).
  upnp        Direct UPnP AVTransport (Yamaha MusicCast, any DLNA renderer):
              SetAVTransportURI + Play, RenderingControl volume set/restore,
              ack = TransportState PLAYING -> STOPPED. A PLAYING renderer is
              sent Stop first (`stopped_first`); a clip the renderer never
              fetches within the audible estimate + 5 s ends ok:false with
              `reason: renderer_did_not_fetch`. `pause` is a Stop when the
              renderer has no Pause (`paused_as: stop`); `resume` plays only
              from PAUSED_PLAYBACK.
  sonos_clip  Direct Sonos audioClip over the player's local websocket
              (wss://<host>:1443, the API Home Assistant's announce uses):
              plays over whatever is on, own clip volume, ack = the player's
              audioClipStatus DONE event (measured), else estimated.
  cli         Any executable: argv with {url} {room} {text} {wav} {audible_ms}
              {volume} placeholders; ack = exit 0 (or a JSON line with ack_ms).
  satellite   Vulpine's own small room speaker (a "puck"), through the program that
              connects it: `control_socket` or a loopback `control_url`. That
              program is part of Vulpine; nothing else answers this driver.

More commands, each with usage of its own (`roomctl ambience -h`):
  ambience    play a looping sound in a room for a while: start, stop, status,
              sounds
  calibrate   hear a room's clip levels one after another and keep the best
  render      write a line's speech to a file; nothing is played

positional arguments:
  {init,list,probe,discover,pause,resume,speak,play}
    init                write the default rooms file
    list                rooms and drivers
    probe               driver reachability and current state
    discover            find LAN renderers by SSDP and diff them against the
                        configured rooms
    pause               pause the room's player (Home Assistant and upnp
                        rooms; a upnp renderer with no Pause action is stopped
                        instead: paused_as: stop)
    resume              resume the room's player (Home Assistant and upnp
                        rooms; a upnp renderer resumes only from
                        PAUSED_PLAYBACK, never after a Stop-shaped pause)

optional arguments:
  -h, --help            show this help message and exit
"##;
pub const TOP_USAGE: &str = r##"usage: roomctl [-h] {init,list,probe,discover,pause,resume,speak,play} ...
"##;
pub const INIT_HELP: &str = r##"usage: roomctl init [-h] [--force]

optional arguments:
  -h, --help  show this help message and exit
  --force
"##;
pub const INIT_USAGE: &str = r##"usage: roomctl init [-h] [--force]
"##;
pub const LIST_HELP: &str = r##"usage: roomctl list [-h]

optional arguments:
  -h, --help  show this help message and exit
"##;
pub const LIST_USAGE: &str = r##"usage: roomctl list [-h]
"##;
pub const PROBE_HELP: &str = r##"usage: roomctl probe [-h] --room ROOM

optional arguments:
  -h, --help   show this help message and exit
  --room ROOM
"##;
pub const PROBE_USAGE: &str = r##"usage: roomctl probe [-h] --room ROOM
"##;
pub const DISCOVER_HELP: &str = r##"usage: roomctl discover [-h] [--timeout TIMEOUT]
                        [--fetch-timeout FETCH_TIMEOUT] [--alexa]

optional arguments:
  -h, --help            show this help message and exit
  --timeout TIMEOUT     seconds to collect M-SEARCH replies per search type
  --fetch-timeout FETCH_TIMEOUT
                        seconds to fetch each device description
  --alexa               list Echo candidates from Home Assistant's Alexa Media
                        Player instead of SSDP
"##;
pub const DISCOVER_USAGE: &str = r##"usage: roomctl discover [-h] [--timeout TIMEOUT]
                        [--fetch-timeout FETCH_TIMEOUT] [--alexa]
"##;
pub const PAUSE_HELP: &str = r##"usage: roomctl pause [-h] --room ROOM

optional arguments:
  -h, --help   show this help message and exit
  --room ROOM
"##;
pub const PAUSE_USAGE: &str = r##"usage: roomctl pause [-h] --room ROOM
"##;
pub const RESUME_HELP: &str = r##"usage: roomctl resume [-h] --room ROOM

optional arguments:
  -h, --help   show this help message and exit
  --room ROOM
"##;
pub const RESUME_USAGE: &str = r##"usage: roomctl resume [-h] --room ROOM
"##;
pub const SPEAK_HELP: &str = r##"usage: roomctl speak [-h] --room ROOM --text TEXT [--voice VOICE]
                     [--mood MOOD] [--stream] [--no-stream] [--volume VOLUME]
                     [--base-volume BASE_VOLUME] [--clamp-volume] [--quiet]
                     [--owner OWNER] [--settle-s SETTLE_S] [--dry-run]

optional arguments:
  -h, --help            show this help message and exit
  --room ROOM
  --text TEXT
  --voice VOICE
  --mood MOOD           speak in this mood of the mood bank
  --stream              render while the player fetches (sonos_clip only; the
                        target's "stream" is the default)
  --no-stream           force the whole-file path
  --volume VOLUME       override the room's clip volume (0-100)
  --base-volume BASE_VOLUME
                        dial-set base clip volume (still follows a louder
                        active player)
  --clamp-volume        clamp an asked --volume to max_volume instead of
                        refusing it
  --quiet               quiet hours: cap the volume at the room's quiet_volume
  --owner OWNER         owner id segment for the URL (the gateway passes the
                        real one)
  --settle-s SETTLE_S   wait after the estimated audible end for the ack
  --dry-run             render + publish, do not drive the player
"##;
pub const SPEAK_USAGE: &str = r##"usage: roomctl speak [-h] --room ROOM --text TEXT [--voice VOICE]
                     [--mood MOOD] [--stream] [--no-stream] [--volume VOLUME]
                     [--base-volume BASE_VOLUME] [--clamp-volume] [--quiet]
                     [--owner OWNER] [--settle-s SETTLE_S] [--dry-run]
"##;
pub const PLAY_HELP: &str = r##"usage: roomctl play [-h] --room ROOM --wav WAV [--volume VOLUME]
                    [--base-volume BASE_VOLUME] [--clamp-volume] [--quiet]
                    [--owner OWNER] [--settle-s SETTLE_S] [--dry-run]

optional arguments:
  -h, --help            show this help message and exit
  --room ROOM
  --wav WAV
  --volume VOLUME       override the room's clip volume (0-100)
  --base-volume BASE_VOLUME
                        dial-set base clip volume (still follows a louder
                        active player)
  --clamp-volume        clamp an asked --volume to max_volume instead of
                        refusing it
  --quiet               quiet hours: cap the volume at the room's quiet_volume
  --owner OWNER         owner id segment for the URL (the gateway passes the
                        real one)
  --settle-s SETTLE_S   wait after the estimated audible end for the ack
  --dry-run             render + publish, do not drive the player
"##;
pub const PLAY_USAGE: &str = r##"usage: roomctl play [-h] --room ROOM --wav WAV [--volume VOLUME]
                    [--base-volume BASE_VOLUME] [--clamp-volume] [--quiet]
                    [--owner OWNER] [--settle-s SETTLE_S] [--dry-run]
"##;
