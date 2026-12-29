# vulpine-extensions

Tools that work around a coding agent or a home. They come from Vulpine, a voice assistant, and run without it, apart
from [a few features](#what-needs-vulpine). They are for people who already run one of these: agents in
[herdr](https://herdr.dev) terminal panes, a house on Home Assistant, or the [Pi](https://pi.dev) coding agent.

Each program runs without the others. They share some source, so build them from a full checkout: one folder copied out
will not build.

## What is inside

| Folder | What it is | You need |
| --- | --- | --- |
| [`herdr/`](herdr/README.md) | `vulpine-herdr`: read what an agent last said, judge check output, sum up worktrees, check an agent's report against git | git; the herdr multiplexer for two of its commands |
| [`home/`](home/README.md) | `vulpine-home`: Home Assistant lights, switches, players and more by names you choose, with the state read back | Home Assistant |
| `room/` | `vulpine-room`: speak a line or play a WAV on one room's speaker | a Sonos, UPnP or Home Assistant speaker |
| `vision/` | `vulpine-vision`: one question about one camera frame | Frigate and a vision model server |
| `frigate-relay/` | `vulpine-frigate-relay`: Frigate's review alerts as signed webhooks | Frigate over MQTT |
| [`pi/`](pi/README.md) | Three Pi extensions: a to-do list, ordered tool batches, task reports | Pi; herdr for the last two |
| `pyjson/`, `support/` | Small libraries the programs share | |

`home/README.md` covers `room`, `vision` and `frigate-relay` too, and `examples/` holds a sample map and rooms file.

## Build the programs

You need Rust 1.91 (`rust-toolchain.toml` picks it) and a C compiler. On Linux you also need the OpenSSL headers
(`libssl-dev` and `pkg-config` on Debian).

```sh
cargo build --release --locked
cargo test --locked --workspace
```

The programs land in `target/release/`. To install one: `cargo install --locked --path herdr`.

## Install the Pi extensions

```sh
pi install git:github.com/voidfab/vulpine-extensions
```

To work on them you need bun 1.4.3: `bun install`, then `bun run typecheck` and `bun test`.

## State of things

- Version 0.1.0, from source only. Nothing here is on crates.io or npm, and command output can still change.
- Daily use is on macOS. Linux is meant to work and gets little use. Windows is not supported.
- The home tools have been used with one house's devices. Yours will differ, so read the map that `vulpine-home init`
  proposes before you let a script act on it.
- Usage lines call two of the programs `homectl` and `roomctl`, their earlier names.

## What needs Vulpine

- Confirming an act. `vulpine-home` never unlocks a lock without a code that only Vulpine's gateway makes, and holds back
  hazard switches and scenes the same way ([details](home/README.md#what-is-refused-until-it-is-confirmed)).
- The `satellite` driver of `vulpine-room`, which talks to Vulpine's own room speaker.

## Not included

- Vulpine itself: the voice gateway, its apps and its speech models.
- herdr, Home Assistant, Frigate, a text to speech server or a vision model server.
- The Pi tools that only work through Vulpine's gateway.
- The recorded replies some tests in the original tree use, because they come from a real house.

## Contributing

This repository is exported from the maintainers' own tree. Issues are welcome. A pull request is read there, and a
change that lands arrives here with the next export rather than as the commit you sent. Report a security problem on
the Security tab ("Report a vulnerability"), not in an issue.

## License

MIT ([LICENSE-MIT](LICENSE-MIT)) or Apache-2.0 ([LICENSE-APACHE](LICENSE-APACHE)), at your option. Some files come
from other people's work and keep their own terms: [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) names each one.
