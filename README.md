# pkgrelay

A package proxy for private forges. It speaks a package manager's protocol on one side (Go's GOPROXY today) and a forge's API on the other (GitLab and GitHub), so `go` can fetch modules from a GitLab instance that has no Go proxy of its own. One instance serves any number of forge hosts, each with its own token.

It runs as a daemon (`pkgrelay serve`, a systemd service through the NixOS module) and has a TUI (`pkgrelay tui`) that attaches over a Unix socket.

## Layout

| Piece | File | Extend by |
|---|---|---|
| Ecosystems (package protocols) | `src/ecosystem/` | implementing `Ecosystem` and adding a config section |
| Upstreams (forges) | `src/upstream/` | implementing `Upstream` and a new `kind` |
| Token sources | `src/token.rs` | a new `TokenSource` variant |
| Cache | `src/cache.rs` | – |
| Daemon, control socket | `src/server.rs`, `src/control.rs` | – |
| TUI | `src/tui/` | – |

Each ecosystem is mounted under a path prefix (`/go`), so a Cargo or npm protocol would sit next to it at `/cargo` or `/npm` on the same port.

## Go

```sh
export GOPROXY=http://127.0.0.1:10000/go,https://proxy.golang.org,direct
export GONOSUMDB=git.example.com,gitlab.example.com
```

Put pkgrelay first. With `proxy.golang.org` first, every private module path is sent to Google's proxy before the request falls through. `GONOSUMDB` stops `go` from asking the public checksum database about private modules. Don't use `GOPRIVATE` for these paths: it also sets `GONOPROXY`, which makes `go` skip every proxy, pkgrelay included.

Routing, in `[go]`:

- `[[go.route]]`: every module under `prefix` comes from `upstream`. The project path is the rest of the module path, minus a `/vN` major suffix, with `project_prefix` in front.
- `[[go.module]]`: an exact module path with an explicit `project` (and an optional `subdir`, for modules whose go.mod isn't at the repo root and whose tags look like `subdir/v1.2.3`).
- `artifactory_compat = true`: packs zips the way the Artifactory upload pipeline did (adds `.jfrog/projects/go.yaml`, plus `version.txt` for commits on or after 2026-08-31). This keeps `go.sum` hashes that were recorded against Artifactory valid. Without it, zips follow the `golang.org/x/mod/zip` rules: no nested modules, no vendored packages, no VCS directories.

Status codes follow what `go` expects. 404 means "not here, try the next GOPROXY entry". Upstream auth failures (expired or revoked tokens) are 502, so `go` stops and shows the real cause instead of falling through to `direct`.

## Tokens

Per upstream, `token` is one of:

| Source | Example | Rotation |
|---|---|---|
| `file` | `{ file = "/var/lib/pkgrelay/gs.token" }` | replace the file, press `r` in the TUI (or wait for the next 401) |
| `credential` | `{ credential = "gs" }` (systemd `LoadCredential=`) | replace the source file, `systemctl restart pkgrelay` |
| `env` | `{ env = "GITLAB_TOKEN" }` | restart |
| `command` | `{ command = ["pass", "show", "gitlab/work"] }` | press `r` |

Token values never appear in logs, only the source (`file:/…`, `credential:gs`, `command:pass`). A `command` that needs gpg-agent fails while the agent has no cached passphrase, because a background service has no pinentry to prompt with.

The GitLab health check reads `/api/v4/personal_access_tokens/self`, so the TUI shows the token's expiry date. It turns yellow 14 days out and red once the token has expired.

## NixOS

```nix
# flake inputs
pkgrelay.url = "github:KaheroH/pkgrelay";

# a NixOS module
{ inputs, ... }: {
  imports = [ inputs.pkgrelay.nixosModules.default ];
  services.pkgrelay = {
    enable = true;
    tuiUsers = [ "kaheroh" ];
    credentials.gs = "/run/secrets/gitlab-gs-token";
    settings = {
      listen = "127.0.0.1:10000";
      upstream = [
        { name = "gs"; kind = "gitlab"; host = "gitlab.example.com"; token.credential = "gs"; }
      ];
      go.route = [
        { prefix = "gitlab.example.com/"; upstream = "gs"; }
        { prefix = "git.example.com/"; upstream = "gs"; artifactory_compat = true; }
      ];
    };
  };
}
```

The unit runs as the `pkgrelay` system user, with `/run/pkgrelay/control.sock` (mode 0660, group `pkgrelay`), `/var/cache/pkgrelay` and `/var/log/pkgrelay`. `ProtectHome=true` is on, so `file` tokens must live outside `/home`.

## TUI

`pkgrelay tui` finds `/run/pkgrelay/control.sock`, else `$XDG_RUNTIME_DIR/pkgrelay/control.sock`, or takes `--socket`.

Three views follow one cursor and zoom left to right: upstreams (row 0 is all of them, with the selected upstream's host, token source, identity, expiry and last check below) › that scope's recent requests › the selected request (trace ID, upstream, cache outcome, timing, error). Under 120 columns only the focused view is drawn.

| Key | Action |
|---|---|
| ←/→ (h/i, h/l) | focus |
| ↑/↓ (e/n, k/j), PgUp/PgDn | move |
| g | jump back to the newest request |
| c | check upstreams now |
| r | re-read every token source, then check |
| p / P | purge the selected package from the cache / purge everything |
| F | flow view of the TUI's own telemetry |
| q | quit |

## Telemetry

JSON logs, rotated daily and kept 14 days: the daemon writes `pkgrelay.<date>.jsonl` (in `log_dir`), the TUI writes `tui.<date>.jsonl` (in `~/.local/state/pkgrelay`). `PKGRELAY_LOG` takes an `EnvFilter` directive (default `info,pkgrelay=debug`).

Every HTTP request gets a trace ID (or keeps an incoming `X-Trace-Id`), and every TUI action sends its trace ID in the control request, so a keypress and the daemon work it caused share one ID. `pkgrelay serve --flow` draws the daemon's topology (ingress › ecosystems › cache, clients and tokens › each upstream host) with rates, health marks, logs and per-trace views in the terminal.

## Commands

```sh
pkgrelay serve [--config FILE] [--flow]
pkgrelay tui [--socket PATH]
pkgrelay check-config [--config FILE]
```

Config defaults to `~/.config/pkgrelay/pkgrelay.toml` or `$PKGRELAY_CONFIG`. See `examples/pkgrelay.toml`.
