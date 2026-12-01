# Test homebrew

Each folder here is a small homebrew program. The tests build it from
source with devkitA64 and libnx into `<folder>.nro`. A test that builds
them has `needs_devkitpro` in its name.

A folder with an `npdm.json` is a test ExeFS instead. The build makes
`<folder>/exefs/` with three files: `rtld` (the test runtime linker in
`rtld/`, converted with `elf2nso`), `main` (the program, converted with
`elf2nso`) and `main.npdm` (from `npdm.json`, with `npdmtool`). It copies
the `romfs` folder of the program to `<folder>/romfs/`. `elf2nso` and
`npdmtool` are in the switch-tools package.

## Install devkitPro on macOS

`pins.toml` gives the package versions in its `[devkitpro]` table. The
tests check that these versions are installed. One unit test in
`src/romfs.rs` runs `build_romfs` of switch-tools without this check.

1. Download `devkitpro-pacman-installer.pkg` from the releases of
   https://github.com/devkitPro/pacman and install it. It installs pacman
   in `/opt/devkitpro` and the `dkp-pacman` command.

   ```sh
   sudo installer -pkg devkitpro-pacman-installer.pkg -target /
   ```

2. Install the packages:

   ```sh
   sudo dkp-pacman -S --needed devkitA64 libnx switch-tools
   ```

If devkitPro is not in `/opt/devkitpro`, set `DEVKITPRO` to its folder.

devkitPro removes old package versions from its server. If `dkp-pacman`
installs other versions than `pins.toml`, run the tests with them, and
change `pins.toml` in the same commit as the changes that they need.

## Build by hand

```sh
make -C tests/homebrew
```

The NROs and the test ExeFS folders go to `target/homebrew/`. pacman gives installed files the build
date of their package, so make cannot see a devkitPro update. After an
update, use `make -B`.

The tests build into Cargo's test folder, `target/tmp/homebrew/`. They
keep the installed package versions in `packages.txt` there, and they
rebuild everything when the versions change.

## CI

devkitPro asks projects not to use pacman on CI. The CI does not build
the test homebrew, and it skips the `needs_devkitpro` tests.

## Third-party files

`font/stb_truetype.h` is stb_truetype v1.28 of
[nothings/stb](https://github.com/nothings/stb), at commit
6b5799bae8a1fe3792691ef4b72ae26434c3e799, as it is. Its license is MIT or
public domain, at the end of the file. Only the font test uses it, to draw
a glyph of a shared font.
