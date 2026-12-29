# One workspace on two machines

This guide mounts the same jj workspace on two Linux machines, A and B. You
edit a file in the mount on A. Within about 2 seconds the new working-copy
commit is on jj-server (usually 0.7 s; see [How fast](#how-fast)), and within
5 seconds B's mount shows the change.

```text
  machine A                                machine B
  ---------                                ---------
  ~/ws1 (FUSE mount)                       ~/ws1 (FUSE mount)
    jjfsd                                    jjfsd
    jj-daemon --+                     +--  jj-daemon
                |                     |
                +---> jj-server <-----+
                      (runs on A, SQLite)
```

Each machine runs jjfsd, which serves the mount, and jj-daemon, which runs jj
commands for it and talks to jj-server. jj-server keeps the repository: its
commits, operations and the workspace's working-copy commit. Here jj-server
runs on A too; it can run anywhere both machines reach.

## Tested with

These commits, on 2026-12-30: steps 3 to 7, with two separate home directories
on one x86-64 Linux machine as A and B.

* [jj-vcs/jj-vfs](https://github.com/jj-vcs/jj-vfs) `e199609f16846f1a10e251f49ff23537d41ed6d7`: jjfsd
* [pashadia/jj](https://github.com/pashadia/jj) `c1bd94c020c4f878c66cc141bb8fed0e45bc4d40`: jj and jj-daemon
* [jj-vcs/jj-server](https://github.com/jj-vcs/jj-server) `8cf94b16ab1fc4d59b311fa5c22d10eb4ffef73a`: jj-server and its `jj`

All steps, builds included, were run on 2026-12-29 on two fresh Ubuntu 24.04
(arm64) virtual machines, with earlier commits: jj-vfs `bac033be`, pashadia/jj
`8a710504` and jj-server `ce33daac`.

Both jj-server and the jj fork build a program called `jj`. This guide puts
the fork's `jj` on `PATH`; it is the one that works in a mount. jj-server's `jj`
is needed only on A, to create the repository and to read the workspace from
the server, and the guide calls it by its full path,
`~/src/jj-server/target/release/jj`.

## 1. Build (both machines)

Install the tools and Rust. jj-vfs and jj-server pin their Rust version in
`rust-toolchain.toml`, and rustup installs it on the first build.

```bash
sudo apt-get update
sudo apt-get install -y git build-essential pkg-config fuse3 curl
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
. "$HOME/.cargo/env"
```

Build jj and jj-daemon from the fork, and jjfsd from jj-vfs, at the tested
commits (leave out the `git checkout` lines to build the latest `main`):

```bash
mkdir -p ~/src && cd ~/src
git clone https://github.com/pashadia/jj.git
git -C jj checkout c1bd94c020c4f878c66cc141bb8fed0e45bc4d40
git clone https://github.com/jj-vcs/jj-vfs.git
git -C jj-vfs checkout e199609f16846f1a10e251f49ff23537d41ed6d7
(cd jj && cargo build --release -p jj-cli -p jj-daemon)
(cd jj-vfs && cargo build --release -p jjfsd)
```

On A only, also build jj-server and its `jj`:

```bash
cd ~/src
git clone https://github.com/jj-vcs/jj-server.git
git -C jj-server checkout 8cf94b16ab1fc4d59b311fa5c22d10eb4ffef73a
(cd jj-server && cargo build --release -p jj-server -p cli)
```

On an 8-core machine, the builds took 10-35 minutes in all, depending on what
else the host was running. They need about 8 GB of disk on A and 6 GB on B,
Rust toolchains included.

## 2. Set up the shell (both machines)

Make a token on A. jj-server refuses connections from other machines unless
it checks a token.

```bash
openssl rand -hex 32 > ~/jj-token && chmod 600 ~/jj-token
```

Copy it to B by hand: print it on A with `cat ~/jj-token`, then on B run
`(umask 077; cat > ~/jj-token)`, paste the token, press Enter and then Ctrl-D.
(`scp` works too if B runs an SSH server; a fresh Ubuntu has none.)

Find A's address with `hostname -I | awk '{print $1}'` on A. On each machine,
write the settings to a file, with A's address in place of `A_ADDRESS`:

```bash
cat > ~/jj-env.sh <<'EOF'
export PATH="$HOME/src/jj/target/release:$HOME/src/jj-vfs/target/release:$PATH"
export SERVER=http://A_ADDRESS:8080
export JJ_SERVER_CLIENT_AUTH_TOKEN="$(cat ~/jj-token)"
EOF
```

Load it in every new shell on A or B before the steps below:

```bash
. ~/jj-env.sh
```

jj-daemon sends the token to jj-server on every call, so it must be in
jj-daemon's environment when it starts.

Once per machine, tell jj who you are; commits made in the mount use it:

```bash
jj config set --user user.name "Your Name"
jj config set --user user.email you@example.com
```

## 3. Start jj-server (A)

```bash
mkdir -p ~/jj-server-data
JJ_SERVER_AUTH_TOKEN="$(cat ~/jj-token)" ~/src/jj-server/target/release/jj-server \
  --host 0.0.0.0 --store-type sqlite --sqlite-path ~/jj-server-data/jj-server.db \
  > ~/jj-server.log 2>&1 &
```

It listens on port 8080 of every interface, keeps metadata in that SQLite file
and file contents next to it. `~/jj-server.log` ends with this line (with
colour codes around its parts when you `cat` it):

```text
2026-12-29T11:31:57.785818Z  INFO jj_server: jj-server listening on 0.0.0.0:8080
```

The connection is plain HTTP, so the token crosses the network unencrypted:
use this only on a network you trust.

## 4. Mount the workspace on A

Create repository `demo` with workspace `ws1` on the server. `~/backing` is
the local workspace that jj-daemon runs commands in; it holds only the server's
address and the repository id.

```bash
~/src/jj-server/target/release/jj server init --server "$SERVER" --create \
  --repo-id demo --workspace-name ws1 ~/backing
```

```text
Initialized remote JJ Server repository (repo_id: demo, project_id: demo)
```

Register the mount with jj-daemon, then start jj-daemon and jjfsd:

```bash
jj-daemon workspace add-vfs --repository-id demo --workspace-name ws1 \
  --mount ~/ws1 --backing ~/backing
jj-daemon serve --head-poll-interval 1 > ~/jj-daemon.log 2>&1 &
sleep 1
jjfsd --daemon-socket "$(jj-daemon socket-path)" --workspace demo/ws1 \
  --mount ~/ws1 > ~/jjfsd.log 2>&1 &
```

jjfsd exits at once if jj-daemon's socket is not there yet, hence the
`sleep 1`. `add-vfs` prints:

```text
Registered VFS workspace ws1 of repository demo on /home/you/ws1
Serve it with: jjfsd --daemon-socket /run/user/1000/jj-daemon/daemon.sock --workspace=demo/ws1 --mount /home/you/ws1
(with the socket of `jj-daemon serve --socket`, if you gave one)
```

`--head-poll-interval 1` makes jj-daemon check the server for changes from
other machines every second. The default with jj-server is every 5 seconds,
which can miss the 5-second bound (see [How fast](#how-fast)).

Give the mount a second to start, then check it:

```bash
cd ~/ws1 && jj status
```

```text
The working copy has no changes.
Working copy  (@) : qwvlwrkl f5d4b233 (empty) (no description set)
Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
```

Your change ID and commit ID differ.

## 5. Mount the same workspace on B

B runs no `jj server init`: `add-vfs --server` creates `~/backing` for the
existing workspace.

```bash
jj-daemon workspace add-vfs --repository-id demo --workspace-name ws1 \
  --mount ~/ws1 --backing ~/backing --server "$SERVER"
jj-daemon serve --head-poll-interval 1 > ~/jj-daemon.log 2>&1 &
sleep 1
jjfsd --daemon-socket "$(jj-daemon socket-path)" --workspace demo/ws1 \
  --mount ~/ws1 > ~/jjfsd.log 2>&1 &
```

Give the mount a second to start, then check it:

```bash
cd ~/ws1 && jj status
```

It shows the same working-copy commit as on A (`qwvlwrkl f5d4b233` here).

## 6. Edit on A, see it on B

On A, write a file in the mount:

```bash
echo 'hello from A' > ~/ws1/hello.txt
```

Within 2 seconds, jj-daemon on A records a new working-copy commit and
publishes it to jj-server. Read the workspace's record from the server, on A:

```bash
~/src/jj-server/target/release/jj server workspace status --workspace-name ws1 --repo-dir ~/backing
```

```text
Workspace: ws1
  User:      you@example.com
  Commit:    84b2e81d6e7ec98638cb0fb4dfe55aeae1cce5ca
  Operation: 50e6fc94e0b287d92cfc2ce9d4489724
  Tree:      9418008fab32e3ec5268b7b8076d2ac06f9d3c72
  Sparse:    (all)
  Modified:  false
```

Before the edit, `Commit` was the one `jj status` showed (`f5d4b233…`). Now it
is the snapshot of the mount with `hello.txt`, the commit that
`jj log -r @ --no-graph -T 'commit_id ++ "\n"'` prints in `~/ws1` on A.
The command reads only the record, so it does not snapshot the mount itself.

On B, within 5 seconds of the save:

```bash
cat ~/ws1/hello.txt
```

```text
hello from A
```

Now run jj in either mount:

```bash
cd ~/ws1
jj status
jj describe -m "greeting from A"
jj log
```

On A this prints:

```text
Working copy changes:
A hello.txt
Working copy  (@) : qwvlwrkl 84b2e81d (no description set)
Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
Working copy  (@) now at: qwvlwrkl 37359257 greeting from A
Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
@  qwvlwrkl you@example.com 2026-12-30 19:04:47 37359257
│  greeting from A
◆  zzzzzzzz root() 00000000
```

A jj command in one mount is a change like any other, and the other mount
follows it. A few seconds later, `jj log` on B prints the same:

```text
@  qwvlwrkl you@example.com 2026-12-30 19:04:47 37359257
│  greeting from A
◆  zzzzzzzz root() 00000000
```

### When both machines change the same file

Changes to different files merge by themselves. When A and B change the same
file before either sees the other's change, both versions stay, as a conflict.
(A change saved after the other one has arrived replaces it, as on one machine.)
To try it, run these two within a second of each other, on A:

```bash
echo 'from A' > ~/ws1/hello.txt
```

and on B:

```bash
echo 'from B' > ~/ws1/hello.txt
```

A few seconds later, `cat ~/ws1/hello.txt` prints the same on both machines,
with both versions between conflict markers:

```text
<<<<<<< conflict 1 of 1
%%%%%%% diff from: qwvlwrkl 37359257 "greeting from A" (the mount's base)
\\\\\\\        to: qwvlwrkl d6401c47 "greeting from A"
-hello from A
+from A
+++++++ the mount's writes
from B
>>>>>>> conflict 1 of 1 ends
```

Here B published second; the sides are the other way round if A does. `jj status`
on both machines ends with:

```text
Warning: There are unresolved conflicts at these paths:
hello.txt    2-sided conflict
```

On the machine that published second, the next jj command also prints, once:

```text
Warning: Before this command, in the background: The mount's writes (hello.txt) conflict with changes made to @ in another mount or workspace: @ now has conflicts, which the mount shows with markers
```

To resolve the conflict, save the file without the markers, in either mount. The
other mount follows.

## 7. Stop and start over

Stop jjfsd before jj-daemon, so that jj-daemon records the last writes in the
mount:

```bash
pkill -INT -x jjfsd
while pgrep -x jjfsd >/dev/null; do sleep 0.5; done
pkill -INT -x jj-daemon
```

On A, stop jj-server last: `pkill -INT -x jj-server`.

These lines stop every jjfsd and jj-daemon that you run on the machine, not only
the ones of this guide.

To start again, run the `jj-daemon serve` and `jjfsd` lines of step 4 or 5
again; the registration stays. To start from scratch, stop everything and
remove the state on each machine. This removes **every** jj-daemon workspace on
the machine, not only `ws1`: the registrations, and the writes that are not in a
commit yet.

```bash
rmdir ~/ws1 && rm -rf ~/backing ~/.local/state/jj-daemon ~/.local/state/jjfsd
```

`rmdir` fails, and nothing is removed, while jjfsd still serves `~/ws1` or when
files were written there while it was stopped.

On A, `rm -rf ~/jj-server-data` removes the server's repository too.

## How fast

Each round wrote a file on A, polled the server's record of `ws1` every 0.1 s
from A, and polled the file on B every 0.05 s. The first row was measured with
the commits above, on one machine. The others were measured with the earlier
commits, on two virtual machines on one host. The network adds almost nothing
in either.

| | Save to server | Save to B |
|---|---|---|
| `--head-poll-interval 1` on B (10 rounds, commits above) | 0.55-0.69 s | 0.65-1.51 s |
| `--head-poll-interval 1` on B (47 rounds) | 0.55-0.67 s | 0.71-1.63 s |
| default interval on B, 5 s (12 rounds) | 0.63-0.66 s | 0.99-5.60 s |
| a second write right after the first was published (7 rounds) | 1.90-2.07 s | |

The save reaches the server about 0.65 s after the write: jjfsd reports the
write, and jj-daemon snapshots and publishes it at once. jj-daemon starts at
most one snapshot every 2 s, so a write that comes less than 2 s after the last
snapshot started waits for the 2-second mark and reaches the server about 2 s
after the write. B follows at its next poll of the server, so its delay is the
server delay plus up to one poll interval. With the default 5 s interval, 3 of
12 rounds took longer than 5 s.

## When a step fails

| What you see | Cause | Fix |
|---|---|---|
| `Error: jj-daemon is not running (nothing listens on /home/you/ws1/.jj/daemon.sock)`, and `Input/output error` when reading a file not read before | jj-daemon is not running on this machine | Start it: `jj-daemon serve --head-poll-interval 1 > ~/jj-daemon.log 2>&1 &`. jjfsd reconnects within 2 s; writes made meanwhile are kept and recorded. |
| `Error: jjfsd is not attached to this workspace; is its mount running?`, or `Error: There is no jj repo in "."` after a clean stop of jjfsd | jjfsd is not running, or jj-daemon refuses it. A missing or wrong token shows this way too: jj-daemon started without `JJ_SERVER_CLIENT_AUTH_TOKEN`, or with another token than the server's | Check `pgrep -x jjfsd` and `~/jjfsd.log`. If jjfsd runs, stop jj-daemon (`pkill -INT -x jj-daemon`), set the token as in step 2 and start it again. jjfsd attaches again within about 15 s. |
| `Internal error: Failed to read operation heads`, then `status: Unavailable, message: "tcp connect error"`, `transport error` … `Connection refused (os error 111)` | jj-server is down, or not reachable at `$SERVER` | Start jj-server (step 3), or fix the address. Writes made meanwhile stay in the mount; jj-daemon retries with a growing delay up to 30 s, and any jj command in the mount retries at once. Until jj-server is back, reading or changing a file or directory that was not read here since jj-daemon and jjfsd started can fail with `Input/output error`; a write that failed is not kept. |
| `ls: cannot open directory '/home/you/ws1': Transport endpoint is not connected` | jjfsd stopped without unmounting (it was killed) | `fusermount3 -u ~/ws1`, then start jjfsd again. |
| `jjfsd: [EINVAL (22)] cannot read --mount /home/you/ws1` … `Transport endpoint is not connected` | The same stale mount, when starting jjfsd | `fusermount3 -u ~/ws1`, then start jjfsd again. |
| `jjfsd: [EINVAL (22)] --mount /home/you/ws1 is not empty` | Files were written to `~/ws1` while jjfsd was stopped. It is an ordinary directory then, so they are only on this machine | Move them out of `~/ws1`, start jjfsd again, and copy them back into the mount. |
| `jj-daemon: Workspace ws1 of repository demo is already registered`, or `jj-daemon: /home/you/ws1 already has a .jj; jjfsd serves the mount's .jj` while it is mounted | `add-vfs` ran before on this machine | Nothing to do if it is the same workspace: start jj-daemon and jjfsd. There is no `workspace remove` yet; to start from scratch, see step 7. |
| `jj-daemon: The backing workspace /home/you/backing is not empty; with --server, add-vfs makes it` | `add-vfs --server` ran before, or `~/backing` exists | As for "already registered". |
| `jj-daemon: status: Unauthenticated, message: "missing authorization metadata header"` or `"invalid bearer token"` | `add-vfs --server` ran without the token, or with another one | Set `JJ_SERVER_CLIENT_AUTH_TOKEN` as in step 2. |
| `jj-daemon: transport error` from `add-vfs --server` | jj-server is not reachable at `$SERVER` | Check that jj-server runs on A and that `SERVER` names A's address. |
| `Error: Failed to inspect remote repository 'demo' on http://…: Failed to read operation heads` from `jj server init` | No token, or a wrong one | Set `JJ_SERVER_CLIENT_AUTH_TOKEN` as in step 2. |
| `Error: refusing to bind non-loopback host '0.0.0.0' without authentication` | jj-server started without `JJ_SERVER_AUTH_TOKEN` | Start it as in step 3. |

The logs are `~/jj-daemon.log`, `~/jjfsd.log` and, on A, `~/jj-server.log`.

## Limits

* Linux only: jjfsd needs FUSE.
* Not every jj command runs in a mount yet. `jj status`, `jj log`, `jj new`,
  `jj edit`, `jj describe`, `jj commit` and `jj file show` do; the full list is
  in the fork's [jj-daemon README](https://github.com/pashadia/jj/blob/main/daemon/README.md#what-runs-through-jj-daemon).
  Others fail with "not supported in jj-daemon workspaces yet".
* jj-daemon and jjfsd must be built from matching versions (they share a
  jj-lib version); build both from the commits above, and restart them together.
* B sees A's changes by polling the server, so it lags by up to one poll
  interval plus the time A takes to publish.
