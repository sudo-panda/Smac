# Smac

Smac is a Nintendo Switch 2 emulator for macOS on Apple silicon, written in
Rust. It is in early development and does not run games yet.

Guest ARM64 code runs natively in a Hypervisor.framework VM. There is no JIT.
Rust code replaces the Horizon kernel and the system services (HLE). Smac
needs no firmware.

## Games

You must supply your own games. Dump them from your own console, then decrypt
and extract them with your own tools. Smac loads only a decrypted, extracted
dump: a loose ExeFS folder (`main`, `main.npdm`, `rtld`, `sdk`, `subsdk*`)
with a `romfs/` folder next to it, or a NUP file that packs such folders.
Smac does not decrypt anything and does not use keys or firmware. It rejects
encrypted containers (NCA, NSP, XCI).

For example:

```text
game/
  exefs/
    main
    main.npdm
    rtld
    sdk
    subsdk0
  romfs/
```

A NUP file is a package of the
[Eglantine](https://github.com/Eglantine-Community/Eglantine) emulator. It
is not encrypted. It holds the loose folders of a game, and can hold its
updates. Smac runs the ExeFS of the update with the highest version, or of
the game if that update has none. It lays the RomFS of the update over the
RomFS of the game.

Smac also loads homebrew NRO files.

## Run

```sh
cargo run -- path/to/game
cargo run -- --seconds 10 path/to/program.nro
cargo run -- --headless frames path/to/program.nro
```

The path is a loose ExeFS folder, the folder that holds it as `exefs/`, a
NUP file, or an NRO file. A window shows the frames of the program, scaled
to fit. Closing the window ends Smac. The texts that the program outputs
with `svcOutputDebugString` go to standard output. `--seconds` stops the
run after that time, with an error. Smac stops at the first SVC or service
command that it does not implement, and gives an error that names it. The
exit status is 0 if the program ended or you closed the window, and 1 for
an error.

`--headless` opens no window. It writes each frame that the program shows
to a PNG file in the folder, `frame-000001.png` and on, and prints the
SHA-256 hash of its RGBA pixels. The PNG files are not compressed: a 1280
by 720 frame takes 3.7 MB.

## Settings window

```sh
cargo run --bin smac-gui
```

`smac-gui` opens a window with the settings: a page for each player (its
profile, controller type, gamepad and bindings; "Bind" waits for the next
key, mouse button or gamepad input, and Escape stops the wait), and a
page for the games folder, whose games run in the same window. While a
game runs, F1 shows or hides the settings, and the keys go to the game
while the settings are hidden. The settings are the files that the next
section describes: the window edits `input.toml`, and game configs in
`games/` stay as files. The games folder is in `config.toml` in the data
folder. The clipboard of macOS is not connected yet.

## Controls

At the start, player 1 has a Pro Controller with the default keyboard
mapping of Ryujinx:

| Pro Controller | Key |
|---|---|
| Left stick | W, A, S, D; F to press it |
| Right stick | I, J, K, L; H to press it |
| A, B, X, Y | Z, X, C, V |
| L, ZL, R, ZR | E, Q, U, O |
| D-pad | the arrow keys |
| Minus, Plus | the `-` and `=` keys |

The keys go to the controllers while the window has the focus. When the
window loses the focus, all the keys go up. In headless mode, the
controllers are connected with no buttons pressed.

### Profiles

The data folder holds the input config and the profiles. It is the folder
of `SMAC_DATA_DIR`, or `~/Library/Application Support/Smac`. For
development, use `SMAC_DATA_DIR=../private/data`.

`input.toml` gives each player a profile, and sets docked or handheld mode:

```toml
docked = true

[players.1]
profile = "keyboard"

[players.2]
profile = "my-joy-con"

[players.3]
profile = "gamepad"
device = "Pro Controller"
```

Host gamepads go to the players with gamepad profiles, in the order in
which the gamepads connect. A player with a `device` gets only the gamepad
with that name.

A game can select its own profiles: `games/<program ID>.toml`, with the
program ID of its NPDM in 16 lowercase hexadecimal digits
(`0100000000001234.toml`), has the same keys and replaces `input.toml` for
that game. NRO files have
no program ID, so they use `input.toml`.

A profile in `profiles/<name>.toml` has the type of the controller
(`pro_controller`, `handheld`, `joy_con_pair`, `joy_con_left` or
`joy_con_right`), the kind of host device (`keyboard` or `gamepad`), and a
binding for each input of the controller:

```toml
controller = "joy_con_left"
device = "keyboard"

[bindings]
dpad_up = "key:ArrowUp"
minus = "key:Minus"
left_stick_up = "key:KeyW"
left_sl = "mouse:left"
```

Keys have their W3C names (`KeyW`, `ArrowUp`, `Minus`), the names of their
places on a US layout. Gamepad profiles bind `button:south` and the other
buttons of SDL3, and halves of axes such as `axis:left_y-` or
`axis:left_trigger+`; their sticks have a deadzone and a range. Smac reads
gamepads with SDL3, only in a run with a window. The
profiles `keyboard` and `gamepad` need no file. Only
player 1 can have a handheld controller, and only in handheld mode
(`docked = false`). Joy-Con 2 controllers use the Joy-Con types.

A gamepad with a gyroscope and an accelerometer gives the motion of its
player's controller: a Joy-Con pair gets the left and the right sensors
of a combined pair. A controller without a source of motion is at rest,
face up. The vibration of a controller makes its gamepad rumble, with the
low- and high-frequency motors that SDL3 gives.

A DSU server (the cemuhook protocol, for example a phone app or a driver
of a controller that SDL cannot read) can give the motion of a player's
controller in place of the sensors of its gamepad. Give the player the IP
address and port of the server, and the slot of the controller (0 to 3):

```toml
[players.1]
profile = "keyboard"
dsu = { server = "127.0.0.1:26760", slot = 0 }
```

Smac reads DSU servers only in a run with a window. The settings window
keeps the DSU slot of a player; edit `input.toml` to change it.

With `mouse = true` at the top of `input.toml` (or "Mouse for the game" in
the settings window), the host mouse is the USB mouse of the programs: the
pointer on a 1280 by 720 screen in the middle of the window, the buttons,
and the moves of a mouse wheel. It is off by default, as in Ryujinx and
yuzu. The Joy-Con 2 mouse mode of Switch 2 games uses hid commands whose
data no public documentation describes, so those commands give an error
that names them.

### Amiibo

The NFC reader of player 1's controller can hold an amiibo: a dump that
you made of your own figure, in the folder `amiibo` of the data folder.
`amiibo = "<file name>"` at the top of `input.toml` puts it on the reader
at the start, and the Games page of the settings window puts one on the
reader, or takes it away, while a game runs.

A dump from a figure is encrypted. To read and write its owner data (the
application area of a game), Smac needs your own amiibo keys as
`key_retail.bin` in the data folder; without them, a game gets only the
character of the amiibo, and other uses stop with an error that names the
file. A decrypted ("plain") dump, as `amiitool -d` writes it, needs no
keys. Smac writes the changes of a game back to the dump, in its format.
The register info (the owner's Mii and the nickname) is not available yet.

## Build

You need a Mac with Apple silicon, [rustup](https://rustup.rs), and the Xcode
command line tools. `rust-toolchain.toml` selects the Rust toolchain, and
rustup installs it on the first build. Run Cargo in this folder, so that
Cargo finds `.cargo/config.toml`.

```sh
git config core.hooksPath .githooks
cargo build
cargo test
```

The first build downloads the open sources of some parts of Smac (see
`pins.toml`), so it needs the network once:

- the zstd source that Smac uses for ZBIC and NUP files;
- the IANA time zone database, which it compiles with the `zic` of macOS;
- open fonts (SIL Open Font License) and fonttools, which make the shared
  fonts with the Python of the Xcode command line tools.

Hypervisor.framework requires the `com.apple.security.hypervisor`
entitlement. `cargo run` and `cargo test` sign each binary with
`entitlements.plist` before it runs (see `.cargo/config.toml` and
`scripts/sign-and-run.sh`).

A test that needs a VM has `needs_vm` in its function name or in the name of
a module that contains it, for example `mod needs_vm`. The name of a file in
`tests/` does not count, because it is not part of the test name. On a Mac
without Hypervisor.framework support, for example a GitHub Actions runner,
skip these tests:

```sh
cargo test -- --skip needs_vm
```

A test with `needs_devkitpro` in its name builds test homebrew from source
with devkitA64 and libnx. See `tests/homebrew/README.md` to install them. To
skip these tests:

```sh
cargo test -- --skip needs_devkitpro
```

## Trace

The HLE kernel writes trace lines to standard error when these
environment variables are `1`:

- `SMAC_TRACE_SVC`: a line for each SVC, with its number, its name and
  X0 to X3.
- `SMAC_TRACE_IPC`: a line for each IPC message, with the service and
  the command.

For example, `SMAC_TRACE_SVC=1 SMAC_TRACE_IPC=1 cargo test -- --nocapture`.

## The clean rule

This repository must stay clean. This rule has priority over all other rules.

- The repository contains no game files, no data extracted from games, no
  keys and no firmware. This includes tests, fixtures, docs, comments, commit
  messages and pull request text.
- Smac needs no keys and no firmware of the Switch. The one exception is
  amiibo: with the user's own amiibo keys (`key_retail.bin` in the data
  folder), Smac reads and writes the dumps that the user made of their own
  figures. The keys and the dumps never go into the repository; tests make
  their keys and dumps in code.
- The repository contains no Nintendo code and no code decompiled or
  disassembled from Nintendo software. Smac is implemented from public
  documentation (the [Switchbrew wiki](https://switchbrew.org), the
  [libnx](https://github.com/switchbrew/libnx) source) and from behavior
  that tests show.
- Tests use only guest programs that we write and homebrew that we build
  from source.
- Logs, traces and dumps from commercial games do not go into the repository,
  issues or pull requests.

The pre-commit hook in `.githooks/` rejects key files, amiibo keys, game
containers, NUP packages, GPU captures, `exefs/` and `romfs/` folders outside
`tests/homebrew/`, files larger than 5 MiB, and lines that look like key
entries. It cannot see into compressed files. CI runs the same hook on the whole tree. The hook is a
second check, not the only check.

## License

Smac is licensed under the Mozilla Public License, version 2.0. See
[LICENSE](LICENSE). If you contribute to Smac, you license your
contribution under the same license.

A Smac build contains the zstd library of
[kinnay/zbic](https://github.com/kinnay/zbic), which is licensed under the
GNU General Public License, version 2. So Smac binaries that you distribute
fall under GPL-2.0. The source of Smac stays under MPL-2.0.
