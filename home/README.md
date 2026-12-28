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
[`examples/home.json`](../examples/home.json) shows its shape. `act` changes only the kinds named in `--allow-kinds`.

**These tools cannot open a lock on their own.** An unlock needs `--confirmed` with a `--confirm-code` made for that one
act. Only Vulpine's gateway makes those codes, and it is not in this repository. Without one the answer is
`confirmation_required`, whatever else you pass. Reading a lock's state and locking it work. The same code is asked for
a subject you name in `--confirm-subjects`, and for a switch whose name sounds like a hazard (a garage door, a heater)
while the map's `hazard_denylist` is on; `"allow_hazard": true` on that switch's row lifts it.

An `https://` Home Assistant address is checked against your system's trusted certificates, so a self-signed one has to
be trusted there first. `vulpine-room` and `vulpine-frigate-relay` do not speak TLS: a room's `ha_url` must be
`http://`, and that token crosses your network unencrypted.

`play_station` looks the station up in the public directory at `radio-browser.info` and tells it the station was played,
which adds one to that station's click count.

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

**A camera.** Put `FRIGATE_URL`, `FRIGATE_USER`, `FRIGATE_PASSWORD`, `VISION_URL`, `VISION_MODEL` and, if your model
server wants one, `VISION_API_KEY` in `~/.config/vulpine/frigate.env`, and your cameras in the `frigate` block of
`home.json`.

```sh
vulpine-vision cameras
vulpine-vision describe --camera front_door --question "Is there a package?"
```

The frame goes to the server you name in `VISION_URL` and nowhere else. Clips need `ffmpeg`; resizing a still uses
macOS's `sips`.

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
- The code follows Python's `json`, `argparse` and `urllib` closely, down to error texts, because these tools replaced
  Python scripts whose output other programs read. That is why `home` and `pyjson` hold their own small parsers.
- The JSON shapes are the tools' interface, but this is version 0.1 and they can still change.
- `home` ports a little Apache-2.0 code and holds Unicode tables; `THIRD_PARTY_NOTICES.md` at the root has both notices.
