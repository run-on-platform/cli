# platform

Manage apps, backups, deployments, DNS, firewall rules and sandboxes from your terminal or pipeline.

The CLI sends credentials only to the platform API. Local deployments encrypt the source archive with age and upload it directly to private storage over HTTPS using a temporary signed URL.

## Install

### macOS and Linux

```sh
curl -fsSL https://github.com/run-on-platform/cli/releases/latest/download/install.sh | sh
```

### Windows

```powershell
irm https://github.com/run-on-platform/cli/releases/latest/download/install.ps1 | iex
```

Both download the binary for your machine, check it against the release's `SHA256SUMS`, and put it on your `PATH` (`~/.local/bin`, or `%LOCALAPPDATA%\platform\bin`). `PLATFORM_INSTALL_DIR` chooses another place and `PLATFORM_VERSION` a particular release.

### Binaries

Every [release](https://github.com/run-on-platform/cli/releases/latest) has an archive and a bare binary for each of:

| System | File |
| --- | --- |
| Linux, x86-64 | `platform-<version>-x86_64-unknown-linux-musl` |
| Linux, ARM64 | `platform-<version>-aarch64-unknown-linux-musl` |
| Windows, x86-64 | `platform-<version>-x86_64-pc-windows-msvc.exe` |
| macOS, Apple silicon | `platform-<version>-aarch64-apple-darwin` |

The Linux binaries are linked statically and run on any distribution. Intel Macs are not built for.

### Updating

```sh
platform update            # install the newest release
platform update --check    # only say whether there is one
```

The new binary is checked against the release's `SHA256SUMS` before it replaces the old one. A copy installed by Homebrew, Scoop or cargo is left to them, and you are told the command to use. On a terminal, a line is shown at most once a day when a newer release exists; it is never shown in a pipeline or when output is piped, and `PLATFORM_NO_UPDATE_CHECK=1` turns it off.

### From source

Needs Rust 1.89 or newer: `cargo install --git https://github.com/run-on-platform/cli`.

## Sign in

```sh
platform auth login     # through the browser
platform auth token     # with an API token from the dashboard's API tokens page
```

- **Through the browser:** you pick the organization and what the program may do on the dashboard's own page, starting at reading only. What is made is an API token of yours, listed and revoked on the API tokens page like any other. `--no-browser` prints the address instead of opening it; where the browser is on another machine, paste back the address it ends on.
- **With an API token:** it is asked for without being shown (or read from standard input), checked with the API, and kept. In a pipeline, set `PLATFORM_TOKEN` instead, which keeps nothing.

`platform auth status` says who you are signed in as and `platform auth logout` forgets it on this machine (the token itself is revoked on the tokens page). `--profile` keeps several sign-ins apart, since a token is for one organization.

## Deploy a local project

From the app directory, preview the files, then deploy to an existing environment. Use the app ID or slug from `platform apps list`.

```sh
platform apps deploy shop --env staging --dry-run
platform apps deploy shop --env staging
platform apps deploy shop --env production --no-wait
```

`platform apps link shop --env staging` remembers the app ID and environment for this directory, profile and API in the CLI configuration directory. After linking, run `platform apps deploy` or override the saved environment for a single run with `--env production`. Without a link or arguments, a terminal prompts for both values and saves them. For CI, pass both explicitly and set `PLATFORM_TOKEN`.

The local deploy dry run produces a file list, sizes and digest without requesting an upload. Add project-specific exclusions to `.platformignore` using Git ignore syntax. The CLI also reads `.gitignore` and skips symlinks, Git metadata, common secret files including `.env*`, dependency directories such as `node_modules` and common build caches. Review the list before sending source. Only regular files that fit ustar paths are supported. Limits are 50,000 files, 1 GiB unpacked and 250 MiB compressed including encryption overhead. The preview measures the compressed archive before encryption.

Node apps (including frameworks and EmDash) and custom PHP apps use their current install and build commands from the archive root. Uploading leaves Git settings unchanged. The token needs deploy management access and read access for status and logs. By default the CLI follows the deployment and exits unsuccessfully on failure or cancellation. With `--no-wait`, it returns the queued deployment immediately after upload. To rebuild an earlier retained upload, use `platform apps deployments redeploy shop DEPLOYMENT_ID --env staging`.

## Commands

The program holds no list of what the API can do. Each run it reads the API's own description and makes its commands from it, so a route added to the API is a command the same day, with nothing to upgrade. `platform operations` lists every command beside its route, and `platform <command> --help` shows what it does and takes.

Use an app ID or slug from `platform apps list`. Choose an environment explicitly with `--env production` or `--env staging` when a command acts on one environment. Commands for staging itself already identify their target. Creating staging starts a fresh installation. Running it again leaves existing staging data in place.

```sh
platform apps list
platform apps get shop
platform apps staging create shop
platform apps staging wake shop
platform apps backups list shop --env production
platform apps backups create shop --env production --note "before the upgrade"
platform apps deployments list shop --env staging
platform apps copies create shop --source production --destination staging --dry-run
platform sandboxes exec sb_123 --command "ls -la" --stream
platform sandboxes files get sb_123 --path report.csv --out report.csv
```

A copy overwrites files and the database at the destination. Preview it first. `platform apps delete shop` deletes the whole app. To remove staging alone use `platform apps environments delete shop --env staging`.

A body's fields are flags (`regionId` is `--region-id`): `--flag` or `--flag=false` for true and false, a flag given once for each item of a list, `key=value` for named values. `--input` gives the whole body as JSON (written out, `@file`, or `-` for standard input) with flags set over it, `--upload` sends a file, and `--out` writes an answer to a file.

`platform api <METHOD> <PATH>` asks a route by its address. Use it in scripts that need to call a specific API path directly.

An answer is laid out for reading on a terminal: names as words, sizes, times and lengths of time in the units a person reads, measurements over time as a line each, and an identifier always whole. Where a table is wider than the terminal, whole fields are left out and named beneath, rather than every cell cut short. It is the API's JSON when piped or with `--json`, which always has everything; `--table` lays it out when piped too. A command that deletes asks first on a terminal, and elsewhere needs `--yes`.

## `--dry-run`

For API commands, add `--dry-run` to see what it would send and have the API check it, without anything being done:

```
$ platform apps delete shop --dry-run
Dry run: nothing was done, and nothing has changed.

DELETE https://app.runonplatform.com/api/v1/apps/shop
Authorization: Bearer pat_…x7Qd (from profile "default")
Needs the permission: project.delete, environment.delete

The API checked this and would let it through: the token, what it reaches, the permission and the fields are all in order.
```

The API checks what it checks for any request: the token, where it came from, what it reaches, the permission, suspension and the body's fields. It does not carry the request out, so what only doing it finds (a name already taken, a limit reached) is not known. Exit status is 0 if it would be let through, 1 if refused, 2 if a required field is missing.

## `platform doctor`

When something is not working, `platform doctor` looks at each thing a command depends on, in the order a request meets them, and says which is wrong and what to do: settings, a proxy in the environment, finding and reaching the address, TLS, the clock, the API's description, and whether the API accepts your token, for which organization and from what address. `platform doctor network`, `api`, `auth` or `config` looks at one part. It never prints a token.

`--debug` on any command says each request and how it was answered, on standard error: never a token, a body or a query string.

## Settings

| Variable | What it is |
| --- | --- |
| `PLATFORM_TOKEN` | An API token to use for this run, instead of a saved sign-in. Secret |
| `PLATFORM_API_URL` | The dashboard's address, if not `https://app.runonplatform.com` |
| `PLATFORM_PROFILE` | Which saved sign-in to use (`default`) |
| `PLATFORM_CONFIG_DIR` | Where sign-ins are kept |
| `PLATFORM_NO_UPDATE_CHECK` | Set to `1` to never be told of a newer release |

Sign-ins are kept in `credentials.json`, readable by you alone, in `%APPDATA%\platform` on Windows and `$XDG_CONFIG_HOME/platform` or `~/.config/platform` elsewhere. They are sent only to the address they were made for, and a token is sent only over TLS (or to this machine itself).

## Exit status

`0` done; `1` the API refused the request; `2` the command line is wrong; `3` nobody is signed in, or the API no longer accepts who is; `4` the API could not be reached.

## Development

```sh
cargo test          # unit tests, and the program itself against a stand-in dashboard on loopback
cargo clippy --all-targets -- -D warnings
PLATFORM_API_URL=http://localhost:5173 cargo run -- doctor
```

A release is made by setting `version` in `Cargo.toml` and pushing the tag `v<version>`: `.github/workflows/release.yml` builds each system's binary, writes `SHA256SUMS` and publishes them with the installers. Homebrew and Scoop are published too once a tap and a bucket are named in the repository's variables (`HOMEBREW_TAP`, `SCOOP_BUCKET`) with tokens in its secrets (`HOMEBREW_TAP_TOKEN`, `SCOOP_BUCKET_TOKEN`).

## Licence

[MIT](LICENSE).
