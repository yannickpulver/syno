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
```

`cp` and `mv` stop on a file that already exists at the destination. Pass `--overwrite` to replace it or `--skip` to keep it.

Without `*` or `?`, the pattern matches anywhere in the name, case-insensitive.

`SYNO_DEBUG=1` prints every API response to stderr.

## Release

Bump `version` in `Cargo.toml`, then push a matching tag:

```sh
git tag v0.1.0 && git push origin v0.1.0
```

The workflow builds a universal macOS binary, attaches it to the GitHub release and updates `Formula/syno.rb` in `yannickpulver/homebrew-tap`. It needs the `HOMEBREW_TAP_TOKEN` secret.
