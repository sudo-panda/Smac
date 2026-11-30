# Test homebrew

Each folder here is a small homebrew program. The tests build it from
source with devkitA64 and libnx into `<folder>.nro`. A test that builds
them has `needs_devkitpro` in its name.

## Install devkitPro on macOS

`pins.toml` gives the package versions in its `[devkitpro]` table. The
tests check that these versions are installed.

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

The NROs go to `target/homebrew/`. pacman gives installed files the build
date of their package, so make cannot see a devkitPro update. After an
update, use `make -B`.

The tests build into Cargo's test folder, `target/tmp/homebrew/`. They
keep the installed package versions in `packages.txt` there, and they
rebuild everything when the versions change.

## CI

devkitPro asks projects not to use pacman on CI. The CI does not build
the test homebrew, and it skips the `needs_devkitpro` tests.
