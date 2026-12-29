# Purilo

(from Esperanto "a cleaning tool")

Frees the disk space taken by build outputs and caches:

- `target/` of Rust projects under `~` (through `cargo clean`)
- `node_modules/` of JavaScript projects under `~`
- the [kache](https://github.com/kunobi-ninja/kache) build cache
- temporary files of finished Claude Code sessions
- the npm cache, when npm is installed (through `npm cache clean --force`): downloaded packages
  and registry responses, not what `npx` installed
- the Docker build cache, when Docker is installed (through `docker builder prune -a -f`). It is
  skipped when the current Docker context or `DOCKER_HOST` points to another machine.
- garbage in the Nix store, when Nix is installed (through `nix-collect-garbage`): store paths
  that no GC root refers to. It is always this machine's default store, whatever `NIX_REMOTE`
  or `nix.conf` say, and the whole of it: in a multi-user install that includes what other
  users built. It is skipped when `NIX_STORE_DIR`, `NIX_STATE_DIR` or `NIX_DAEMON_SOCKET_PATH`
  point Nix elsewhere.

It leaves alone anything that may still be in use:

- projects that a running process uses (a dev server, a language server, a shell in them);
- projects changed in the last 24 hours, or in the last 2 hours when their `target/` or
  `node_modules/` takes more than 5 GiB;
- Claude Code sessions that are running or changed in the last 24 hours;
- Docker images, containers and volumes, and the build cache that a running build uses;
- Nix store paths reachable from a registered GC root, which include every profile generation
  (purilo does not delete generations, so rollbacks keep working), and store files of running
  programs, as far as Nix can detect them.

## Usage

```
purilo
```

It prints what was cleaned and kept, and how much space was freed. Ctrl-C stops before the
next item and still prints the report.
