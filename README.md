# syno

Search files on a Synology NAS from the terminal. The NAS runs the search itself (FileStation API), so nothing is walked over SMB.

## Install

```sh
brew install yannickpulver/tap/syno
syno setup
```

`syno setup` asks for address, port, user and password, checks the login and asks for default search folders. Settings go to `~/.config/syno/config.json`, the password to the macOS keychain. Run it again to change anything.

## Use

```sh
syno find DSCF4358                 # in the default folders
syno find bern --dirs              # folders only
syno find "*.mp4" --in /video      # another folder (repeatable)
syno find hochzeit --all           # every shared folder (slow on a big NAS)
syno find sunset --ext raf --json  # one JSON object per hit
syno shares                        # list shared folders
syno thumb /photo/a.jpg -o previews  # download thumbnails (--size small|medium|large)
syno cp /photo/a.jpg /photo/b /backup  # copy into /backup, on the NAS itself
syno mv /photo/old /archive          # move
syno get /photo/a.jpg -o originals   # download the files at full size
```

`cp` and `mv` stop on a file that already exists at the destination. Pass `--overwrite` to replace it or `--skip` to keep it.

Without `*` or `?`, the pattern matches anywhere in the name, case-insensitive.

## Index

A search on the NAS takes 30 seconds or more. `syno index` lists every file in the default folders once and stores the list in `~/.cache/syno/index.tsv`. From then on, `syno find` searches that list locally and answers in about a second, without logging in to the NAS.

```sh
syno index                            # the default folders (--in PATH, --all work too)
syno find --path bern --path export --ext jpg   # every JPG with "bern" and "export" in its path
syno find DSCF4358 --live             # skip the index, ask the NAS
```

The index does not update itself: files added on the NAS show up after the next `syno index`. `syno find` prints how old the index is, and asks the NAS when the index does not cover the searched folders. Once the index is older than two weeks, every command reminds you to refresh it.

`thumb` and `get` write to the current folder by default and overwrite files with the same name. Two NAS files with the same name in one call become `name.jpg` and `name (2).jpg`.

`SYNO_DEBUG=1` prints every API response to stderr.

## Release

Bump `version` in `Cargo.toml`, then push a matching tag:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The workflow builds a universal macOS binary, attaches it to the GitHub release and updates `Formula/syno.rb` in `yannickpulver/homebrew-tap`. It needs the `HOMEBREW_TAP_TOKEN` secret.
