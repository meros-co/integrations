# integrations

Control and monitoring for production equipment: audio consoles, video
switchers and routers, cameras, recorders, lighting desks, wireless
microphones, projectors and playback software.

Each device is implemented once, in a Rust library, and used from Rust, C,
Node, Python or a local HTTP service.

This project is pre-release. Every integration is written from the
manufacturer's documentation and tested against simulated devices. None has
been tested against real hardware yet.

## Using it

| Package | Name |
|---|---|
| Rust | `meros-integrations` (`crates/core`) |
| C | static library and header (`bindings/c`) |
| Node | `@meros/integrations` (`bindings/node`) |
| Python | `meros-integrations` (`bindings/python`) |
| HTTP service | `meros-integrations serve` (`crates/sidecar`) |

All of them run the same library, so a device behaves the same way whichever
one you use. The C library also builds for Android and iOS: see
[docs/MOBILE.md](docs/MOBILE.md).

Pin an exact version. A new release can change what is sent to your hardware.

Each device type is one **integration**, named by its spec id
(`sennheiser-ew-dx`, `shure-wireless`, `sony-camera`, ...; the full list is
in [DEVICES.md](DEVICES.md)). You choose which integrations you get, one by one,
or by vendor (`vendor-sennheiser`, `vendor-sony`, ...), or `all`.

The `tally` feature (Rust) adds a tally hub, `meros_integrations::tally`,
for a consumer that needs to know whether each of its own cameras or streams
is on program or preview. It builds in the ATEM, vMix, OBS Studio,
TriCaster, TSL UMD listener and Tally Arbiter integrations, opens each
switcher once however many cameras or streams watch it, and only receives
tally. Keyers, layers and overlays count as the switcher reports them, and a
disconnected switcher lights nothing. A consumer that keeps its own switchers
can give them to `tally::compute`, which also follows a program from one
switcher into another.

**When building**, name the integrations to build in. Every other
integration, with its spec, code, discovery and dependencies, is left out:

| Package | How to choose |
|---|---|
| Rust | `meros-integrations = { version = "...", features = ["sennheiser-ew-dx", "shure-wireless"] }` |
| C | `cargo build --release -p meros-integrations-c --no-default-features --features meros-integrations/sennheiser-ew-dx,meros-integrations/shure-wireless` |
| Node | `MEROS_INTEGRATIONS=sennheiser-ew-dx,shure-wireless npm run build` (in `bindings/node`) |
| Python | `python build_dev.py --integrations sennheiser-ew-dx,shure-wireless` (in `bindings/python`), or for a wheel `maturin build --release --no-default-features --features meros-integrations/sennheiser-ew-dx,meros-integrations/shure-wireless` |
| HTTP service | `cargo build --release -p meros-integrations-sidecar --no-default-features --features meros-integrations/sennheiser-ew-dx,meros-integrations/shure-wireless` |

The Rust crate builds no integration unless you name some. The C library,
Node and Python packages and the HTTP service build all of them unless you
name some. The features are listed in `crates/core/Cargo.toml`; each package's README
has the details.

**When starting the core**, you can narrow it further to some of the
integrations it was built with: pass their spec ids or vendor groups as
`devices` in the core options (`CoreOptions::new().devices([...])` in Rust,
the options JSON in C, `new Core({ devices })` in Node, `Core(devices=...)` in
Python, `--devices a,b,c` for the HTTP service). Only those devices are
listed, opened and discovered.

**The catalog** (`catalog` in every package, `GET /v1/catalog` from the
HTTP service) describes every integration in the build: its models,
commands and their parameters, settings, state (each number with its
`unit`, and `scale` where it is reported as the device counts it), every
periodic read with how often it runs (`polls`, with `interval_ms` at the
default settings), every subscription it renews on a timer (`renewals`,
listed apart from the polls, with `interval_ms` the same way), and every
port it uses with its default (`ports`), including the integrations that
have no default port and need one given.

**When opening a device**, the core normally keeps its state current:
it subscribes to changes, reads the state on connecting, and polls where it
has to. Open it with `monitor: false` to send commands only. The core then
asks for nothing but what commands and its connection check need, so it
doesn't take a subscription slot the device has few of (a Behringer WING has
one). Each device's most recent request-to-reply time is reported as
`latency_ms` on its snapshot and `alive` events.
Each polled group of state has a `polled.<group>` key, when the core last
had an answer to it in Unix seconds, so a consumer can tell fresh data from
stale.

**Settings and credentials** belong to the consumer, and the core persists
nothing. A device's settings can be changed while it is open with
`update_settings` (`updateSettings` in Node, `mi_update_settings` in C,
`POST /v1/settings` from the HTTP service): they are merged into its current
ones and checked against the spec first. A cloud service signed in to with
OAuth 2 (YouTube, Planning Center) is opened with the tokens from the
consumer's own sign-in, made with its own registered application; the core
refreshes the access token before it expires and reports each new token in a
`credentials` event, which the consumer must store. After a refused refresh
(the user revoked access) the device reports `unauthorized` until the consumer
signs the user in again and passes the new tokens with `update_settings`. A
product that cannot ship its client secret points the `token_url` setting at
its own token proxy. Where a service requires the token to be checked on a
schedule (Twitch: on start and hourly), the core does that too.

A cloud service that follows one of an account's things (a YouTube broadcast,
a Twitch channel, a Planning Center plan) can be opened before it is chosen:
such a setting carries `select` in the catalog, naming the command that
lists the choices. Until it is set, the commands that need it fail saying so
(each command lists the settings it `needs`) and only account-level state is
read; setting it with `update_settings` reads the choice at once.

A consumer never calls a platform's API itself, sign-in aside. Facebook Live
acts for a Page with that Page's access token, which the core also gets: the
consumer signs the operator in (Facebook Login, its own Meta app), opens
`facebook-account` with the user token, runs `list_pages` (or
`list_page_names`, then `get_page_token` for the Page picked), shows a Page
picker, closes `facebook-account`, and opens `facebook-live` with the chosen
Page's id and token. Page tokens come back only as command values, never in
state or logs. A Page token lasts only an hour unless the user token was
first exchanged for a long-lived one, which takes the app secret and so the
product's own server (`specs/facebook-account.yaml` quirks).

**Events** come from one queue, the same JSON in every package (SPEC.md,
Events). A listener such as `osc-listener`, which hears OSC from any control
surface and is opened with no host, reports each message it receives as a
`message` event, even when it repeats the last, so a button pressed twice
arrives twice; a slow consumer loses state patches before it loses those.

**JSON keeps its key order.** Devices read query strings, bodies and signed
fields in the order a spec gives them, so the core's JSON objects keep their
keys in order, and so does the JSON every package hands out. In Rust, values
are `meros_integrations::value::Value` (built with `meros_integrations::json!`):
the same API as `serde_json::Value`, converted to and from it with `From`.
Linking the core does not change how `serde_json` behaves in your own code.

**Streams** (a camera's live view, under a device's `streams` in the
catalog) run only while watched, and a slow reader gets the newest frame,
never a backlog (SPEC.md, Streams). The HTTP service serves a `jpeg` stream
at `GET /v1/devices/{device}/streams/{stream}.mjpg` (MJPEG, which an `<img>`
shows) and `.jpg` (one frame), and a Meros Camera's `meros-preview` stream
at `.frames` (`application/x-meros-preview`): its frames back to back in the
camera's framing, starting on a keyframe and, after frames the reader
missed, resuming only at the next keyframe.

**Files on the host.** Some commands read or write a file on the machine
running the core (an ATEM's still, clip, audio, macro and multiviewer label
transfers; a Sony camera's imports, exports and downloads). A client of the
HTTP service on another machine uploads the file with `POST /v1/files` (the
body, streamed; `?name=` keeps its name), or reserves an output with `POST
/v1/files/reserve`, and passes the returned `transfer:<id>` as the command's
`path`; it fetches an output with `GET /v1/files/<id>`, lists with `GET
/v1/files` and deletes with `DELETE /v1/files/<id>`. The service resolves the
id inside its own transfer folder, so a client never names a host path.
A command that sends a file to a device as a `binary` parameter (a WATCHOUT
show file, a Hippotizer media file, a camera preset, a thumbnail) takes its
bytes as base64 or, in every package, a host file as `{"file": "<path>"}`
(`{"file": "transfer:<id>"}` through the HTTP service): the file is streamed
from disk into the request, never encoded or held whole, so its size does not
matter (SPEC.md §4, "Binary request bodies").
Neither the core nor the service limits a file's size or how long it is kept:
a file stays until the client deletes it, and the folder (`serve
--transfer-dir`) is cleared of the service's files at startup and on a clean
stop (SPEC.md, HTTP service).

**When resuming** after being suspended, or after the network changed, call
`reconnect_all` (`Core::reconnect_all` in Rust, `reconnectAll` in Node,
`reconnect_all` in Python, `mi_reconnect_all` in C, `POST /v1/reconnect_all`
from the HTTP service): every device's connections are opened again at once,
rather than after its own timeouts find them dead. `reconnect` (`POST
/v1/reconnect` with `{device}`) does one device.

**When shutting down**, call `close_all` (`closeAll` in Node, `mi_close_all`
in C) before the process exits. The core refuses new work, gives commands in
flight a few seconds, then closes every device so each ends what it started
on it (subscriptions, metering, sessions). The HTTP service does this itself
on SIGTERM or SIGINT, so it can run under systemd.

## How devices are described

Most devices are described in a YAML file in `specs/`: their models, commands,
parameters, replies and the state they report. The library reads these files
and talks to the device. A command looks like this:

```yaml
commands:
  mute_channel:
    params:
      channel: { type: int, min: 1, max: 32, required: true }
      muted:   { type: bool, default: true }
    send:
      address: /ch/{channel:02d}/mix/on
      args: [ { value: "{muted:bool10}", type: int } ]
```

The X32 uses `0` for muted on `mix/on`, so `bool10` inverts the value. The
format is documented in [SPEC.md](SPEC.md).

Devices whose protocols need more than fixed messages and replies, such as
handshakes, sessions or binary framing, are written in Rust instead. They
still have a YAML file listing their models, commands and quirks, so every
device looks the same to whoever uses the library.

## Devices

[DEVICES.md](DEVICES.md) lists every supported integration, with its vendor
group, transport, models, command count and verification status, and the
devices on the roadmap.

## Verification

Each model records how far it has been tested.

| Status | Meaning |
|---|---|
| `none` | Written from documentation, not tested against hardware |
| `bench` | Tested against the device |
| `field` | In use in a production installation |

A model moves to `bench` or `field` only with a conformance vector recorded
from the device. Every model is currently `none`.

[VERIFICATION.md](VERIFICATION.md) lists the behavior that most needs
checking on real devices, and how to report what you find.

## Repository layout

```
specs/      one YAML file per integration
schema/     JSON Schema for the spec format
vectors/    expected bytes for each command, used by the tests
crates/     the Rust library, the HTTP service and a device simulator
bindings/   C, Node and Python bindings
tools/      spec validator and vector generator
```

## Building and testing

```
cargo test
pip install pyyaml jsonschema
python tools/validate.py
```

`cargo test` runs the library's tests, including every conformance vector.
`validate.py` checks each spec against the schema and the format's rules.

Builds with only some integrations should also pass, for example:

```
cargo test -p meros-integrations --features sennheiser-ew-dx,shure-wireless
cargo test -p meros-integrations --features all
cargo build -p meros-integrations
python tools/check_features.py
```

`check_features.py` builds the library once per integration, each on its own.

## Contributing

Corrections, undocumented device behavior, test results from real hardware
and new devices are all welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT, see [LICENSE](LICENSE). Product names and trademarks belong to their
owners.

Builds with the `blackmagic-atem` integration embed one font, Roboto Regular
2.137 by Google, to draw ATEM multiviewer labels from text. It is licensed
under the Apache License 2.0, included as
[crates/core/assets/fonts/LICENSE-Roboto.txt](crates/core/assets/fonts/LICENSE-Roboto.txt).

The ATEM multiviewer label renderer carries the label box sizes, corner pixels
and coverage-to-palette table from atem-connection (Sofie), which is MIT
licensed; its notice is included as
[crates/core/third-party/LICENSE-atem-connection.txt](crates/core/third-party/LICENSE-atem-connection.txt).

The core's JSON value (`crates/core/src/value`) is serde_json's value code,
which is MIT licensed; its notice is included as
[crates/core/third-party/LICENSE-serde_json.txt](crates/core/third-party/LICENSE-serde_json.txt).
