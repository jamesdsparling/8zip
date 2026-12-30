# 8zip

An archive manager for GNOME, in the style of 7-Zip and Files (Nautilus). Written in Rust with GTK 4 and libadwaita.

- Drag files and folders out of an archive into other applications, or copy and paste them.
- Extraction shows its progress and the estimated time left.
- Browse in Files opens the whole archive as a folder in your file manager.
- Extract from the context menu of Nautilus or from the command line.
- Opens 7z, zip, rar, tar and its compressed forms, ISO, cab, cpio and more, including encrypted and multi-part archives.
- Extraction never overwrites or deletes existing files.

8zip only reads archives; it cannot create or change them. It does not implement the formats itself but runs `7zz`,
`bsdtar` and GNU tar.

![The contents of an archive](docs/screenshots/list.png)

Zoomed out (Ctrl+minus), the list is compact:

![The same archive in the compact list](docs/screenshots/list-compact.png)

## Run

Needs x86_64 Linux, [Nix](https://nixos.org) with flakes, and FUSE (`fusermount3`) for dragging, copying and Browse in
Files.

```sh
nix run . -- archive.7z
```

The command is called `8z`:

```sh
8z archive.7z                       # open an archive
8z --extract-here archive.7z        # -x: extract next to it, several items in a new folder
8z --extract-all-here archive.7z    # -X: extract every item next to it, with no new folder
```

The Nix package includes the desktop entry and the Nautilus extension, which needs nautilus-python. It builds `7zz` with
RAR support, which includes unRAR code under its own licence.

Dragging works into Nautilus, Thunar and Nemo. Dolphin has not been confirmed.

## Development

```sh
nix develop -c cargo run -- archive.7z
tools/check.sh        # format, lint and tests
tools/e2e/all.sh      # real drags into real file managers, in a private headless session
```

[docs/architecture.md](docs/architecture.md) explains the design.

## Licence

Copyright © 2026 James Sparling. Free software under the [GNU General Public License v3.0](LICENSE) only: you may use,
change and share it, and anything you publish that is based on it must be under the same licence, with its source.
