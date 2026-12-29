# Home tools

Command line tools for a house that already has some of this running: Home Assistant, Sonos or UPnP speakers, Frigate
cameras. Each command does one thing, prints JSON that says what happened, and exits with a code a script can test.
They were written so that a voice assistant could act on a home and prove what it did, and they work the same from a
shell, cron or your own program.

| Program | What it does |
| --- | --- |
| `vulpine-home` | Turns lights, switches, media players, thermostats and other Home Assistant entities on or off or sets them, by a name you choose; reads the state back; undoes it; tells you what changed over the last hours; prints events as they happen. |
| `vulpine-room` | Speaks a line or plays a WAV on one room's speaker (Sonos, UPnP, Home Assistant, Alexa through Home Assistant, or your own command). |
| `vulpine-vision` | Fetches one still, or an event's clip, from Frigate and asks a vision model one question about it. |
| `vulpine-frigate-relay` | Listens for Frigate's review alerts over MQTT and posts each one to a local URL, signed the Standard Webhooks way. |

Build them from the repository's root ([README](../README.md)); the programs land in `target/release/`.

## Try it

**Home Assistant.** Make a long-lived access token on your Home Assistant profile page and put it in an env file only
you can read:

```sh
mkdir -p ~/.config/vulpine
printf 'HA_LONG_LIVED_TOKEN=%s\n' "<your token>" > ~/.config/vulpine/room-speaker.env
chmod 600 ~/.config/vulpine/room-speaker.env

vulpine-home init --url http://homeassistant.example:8123   # writes a proposed map
vulpine-home list                                           # the subjects it knows
vulpine-home act --subject office/light --verb on --allow-kinds light
vulpine-home recap --since 3h
```

Read the proposed map (`~/.config/vulpine/home.json`) before you use it, and delete what a script should never touch.
[`examples/home.json`](../examples/home.json) shows its shape. `act`, `undo` and `restore` change only the kinds named in
`--allow-kinds`. Without that option those are lights, switches, scenes and media players.

### What is refused until it is confirmed

Some acts answer `confirmation_required` and change nothing:

- unlocking a lock, always;
- a switch, a scene, or a plug mapped as a light, when its entity, label or subject has a hazard word in it (garage,
  door, heater, unlock and about thirty more);
- any row you mark `"tier": "confirm"` in the map, whatever its kind. A lock ignores the mark: unlocking already asks,
  and locking never does;
- a subject you name in `--confirm-subjects`.

To confirm, a caller passes `--confirmed` with a `--confirm-code` made for that one act. **Only Vulpine's gateway makes
those codes, and it is not in this repository.** So with these tools alone you cannot unlock a lock at all, and the only
way to use a hazard row is to lift the check: `"allow_hazard": true` on the row, or `"hazard_denylist": false` at the
top of the map, which turns off both the word check and the `tier` mark for every row.

**A scene can do whatever Home Assistant put in it, and that includes unlocking a door.** These tools see a scene's name,
not its contents, so a scene called "Leaving" that opens the garage runs without a question. Mark such a scene
`"tier": "confirm"`, take it out of the map, or leave `scene` out of `--allow-kinds`. The same goes for a switch or a
light that starts an automation in Home Assistant.

### Commands that act without `--allow-kinds`

- `camera-ptz` moves a camera. It works only on a camera whose row in the map's `frigate` block has a `ptz` setting.
- `ring-snapshot` asks each camera in the map's `ring` block for a new picture.
- `notify` sends one push through the Home Assistant notify service named in its input.

Every `vulpine-room` command that plays, pauses or resumes a speaker also acts at once. The rooms file is its only list
of what it may touch.

### Network

- `vulpine-home` checks an `https://` Home Assistant address against your system's trusted certificates, so a
  self-signed one has to be trusted there first.
- `vulpine-room` reaches Home Assistant over plain HTTP only: a room's `ha_url` must be `http://`, and the token crosses
  your network unencrypted.
- `vulpine-room` does use TLS for a Sonos speaker's own local API (`wss://<speaker>:1443`), with **certificate and host
  name checks turned off**, because a Sonos player's certificate does not match its address. Another device on your
  network could pose as the speaker. It would get the address of the sound file, the volume and a public API key, and no
  token.
- `vulpine-frigate-relay` does not use TLS.
- `play_station` looks the station up in the public directory at `radio-browser.info` and tells it the station was
  played, which adds one to that station's click count. Anyone can add a station there, so a stream address that is
  `localhost` or a private, loopback or link-local IP address is skipped. A host name is not looked up first, so a name
  that leads to a private address is not caught.

**A room's speaker.** `vulpine-room init` writes `~/.config/vulpine/rooms.json` with no rooms in it. Copy one from
[`examples/rooms.json`](../examples/rooms.json), put in your speaker's address, and set `url_server.bind` to this
computer's own address on your network, because the speaker fetches the sound from here.

```sh
vulpine-room discover                                # UPnP players that answer on the network
vulpine-room play --room office --wav hello.wav
vulpine-room speak --room office --text "Dinner is ready."
```

`speak` needs a text to speech server that answers `POST /v1/audio/speech` (the `tts` block of the rooms file names
it). None is included. `play` needs no server.

Two refusals are fixed in the code and no setting lifts them. A row is never played if its room, entity, notify service
or label contains `garage_door` or `garage-door`: in the house this was written for, a garage switch showed up as a
speaker. A row with `"group": true` or `everywhere` in one of those names is refused too, because the tool speaks to one
room at a time.

The `satellite` driver and `calibrate`'s `--puck-room` are for Vulpine's own small room speaker, called a puck in the
code. The program that connects it is part of Vulpine and is not published here. Without one, pass `--no-puck` to
`calibrate` to skip its extra test line.

**A camera.** Put `FRIGATE_URL`, `FRIGATE_USER`, `FRIGATE_PASSWORD`, `VISION_URL`, `VISION_MODEL` and, if your model
server wants one, `VISION_API_KEY` in `~/.config/vulpine/frigate.env`, and your cameras in the `frigate` block of
`home.json`.

```sh
vulpine-vision cameras
vulpine-vision describe --camera front_door --question "Is there a package?"
```

The frame goes to the server you name in `VISION_URL` and nowhere else. Clips need `ffmpeg`; resizing a still uses
macOS's `sips`. The `tag` command is a stub: the AprilTag detector is not included, so it always answers
`detector_unavailable`.

**Frigate alerts.** Every command takes the file with the signing secret as `--env-file`. Pass it each time: without it
the relay looks only for files Vulpine's own install writes, and says it found none.

```sh
vulpine-frigate-relay new-secret --env-file ~/.config/vulpine/relay.env   # makes the secret
vulpine-frigate-relay probe --env-file ~/.config/vulpine/relay.env        # sends one signed test
vulpine-frigate-relay run --env-file ~/.config/vulpine/relay.env          # stays up
```

It posts only to a loopback address, by default `http://127.0.0.1:8796/hooks/frigate` (`--url` names another); the
program that listens there is yours to supply. `run` reads the broker's address from `~/.config/vulpine/mqtt.env` or the
file you give as `--mqtt-env`: `MQTT_HOST` (default `127.0.0.1`), `MQTT_PORT` (default `1883`), and `MQTT_USER` and
`MQTT_PASSWORD` if the broker wants them. The MQTT connection has no TLS, so the password and the alerts cross your
network unencrypted. `vulpine-home` reads Frigate and Ring over MQTT the same way.

## Good to know

- Usage lines and messages call the first two programs `homectl` and `roomctl`, their names inside the project they
  come from. Scripts that parse the output can rely on that.
- The Home Assistant token is in a file called `room-speaker.env` because `vulpine-room` had it first. Both programs
  read it.
- A crash prints a line that says `Traceback` and `no Python frames`, then the error, and exits with 1. That is the
  shape the Python versions had. There is no Python here.
- The code follows Python's `json`, `argparse` and `urllib` closely, down to error texts, because these tools replaced
  Python scripts whose output other programs read. That is why `home` and `pyjson` hold their own small parsers.
- The JSON shapes are the tools' interface, but this is version 0.1 and they can still change.
- `home` ports a little Apache-2.0 code, translates parts of Python's standard library and holds Unicode tables;
  `THIRD_PARTY_NOTICES.md` at the root has the notices.
