# LightCraft Sync app icon

A **placeholder** mark, distinct from the upstream LightCraft icon and the ArtCraft brand: two
overlapping photo frames over a teal field, with an amber circular sync arrow.

It is deliberately simple and is not the final artwork. Replace it before a stable public release;
the build reads these files by name, so a drop-in replacement keeps everything working.

## Palette

| Colour | Hex | Used for |
|---|---|---|
| Teal | `#0f5f6b` | the full-bleed field |
| Cream | `#f3eee2` | the two photo frames |
| Amber | `#e8a33d` | the sync arrow |

`viewBox="0 0 512 512"`, a rounded-square tile with `rx=112`. macOS files add Apple's transparent
margin (an 824/1024 body); Windows and Linux files use the full-bleed tile.

## Files

| File | What |
|---|---|
| `lightcraft.svg`, `lightcraft-small.svg` | canonical vector |
| `lightcraft-1024.png` | 1024 px render |
| `lightcraft-macos-512.png` | padded macOS runtime icon |
| `lightcraft.icns` | macOS bundle icon |
| `lightcraft.ico` | Windows icon, 16-256 px |
| `hicolor/<n>x<n>/apps/io.github.mrbean56.lightcraftsync.png` | Linux icon theme, 16-512 px |
| `lightcraft-nightly.*` | the deeper-background Nightly derivatives |

The app id is `io.github.mrbean56.lightcraftsync` (Wayland app id, `.desktop` file and hicolor icon
name). Linux installs copy `hicolor/` into `/usr/share/icons/hicolor/` and the `.desktop` file into
`applications/`.

## Licence

The placeholder artwork is part of this repository and is licensed under either of the MIT license
or the Apache License, Version 2.0, at your option (see `LICENSE.txt`).
