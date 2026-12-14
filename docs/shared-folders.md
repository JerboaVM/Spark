# Shared folders

A host directory the guest sees live, as a bind mount: every 9p request
of the guest goes to the host's file system at the moment it is made, so a
change on either side is seen by the other at once. Nothing is copied.

The device is virtio-9p (9P2000.L). The server is in
`crates/core/src/p9/`, its host side in `crates/vmm/src/fs/`.

## Configuration

In the JSON configuration (`--config-file`, or `PUT /shared-folders` with
the whole list before the start):

```json
"shared-folders": [
  {"tag": "virtfs0", "path_on_host": "/Users/me/site", "is_read_only": true},
  {"tag": "virtfs1", "path_on_host": "/Users/me/data"}
]
```

| key | meaning |
|---|---|
| `tag` | the virtio-9p mount tag: 1 to 64 bytes of letters, digits, `-`, `_`, `.`; unique |
| `path_on_host` | an absolute path without `..`, to an existing directory |
| `is_read_only` | the guest may read but not change anything below it (default `false`) |

At most 8 (`max_shared_folders`). From the command line of a development
VM, `--share TAG=PATH[,ro]` does the same.

The Jerboa kernel mounts the Nth folder of the list where the firmware
file `mounts` says, with a line `virtfs<N>:/path`:

```json
"firmware": {"opt/uni/mounts": "/path/to/mounts"}
```

```text
virtfs0:/usr/share/nginx/html
virtfs1:/data
```

`spark --capabilities` and `GET /capabilities` announce
`"shared_folders": true` and `"max_shared_folders": 8`.

## What the guest can do

- The guest sees the files as its root's. What it creates belongs on the
  host to the user Spark runs as (the daemon's user, or `security.run_as`
  on a Linux host started as root), which always keeps read and write
  access to it: the server adds `0600` to a file's mode and `0700` to a
  directory's.
- Its writes reach the host file when the request is answered; `fsync`
  in the guest is `fsync` on the host (`F_FULLFSYNC` on macOS).
- In a read-only folder every change is refused with `EROFS`, by the
  server and again by the host layer.

## What it cannot do

- Leave the folder. Every request names a path from the folder's root, one
  name at a time; `..` never goes above the root, and every name is opened
  relative to the directory opened before it (`openat` with `O_NOFOLLOW`
  on macOS and Linux, `NtCreateFile` relative to a handle with
  `FILE_OPEN_REPARSE_POINT` on Windows). A symbolic link inside the folder
  is never followed by the host, whoever made it and whenever: the guest
  reads its target and resolves it in its own view. A directory swapped
  for a link while a request walks through it is refused, not followed.
- Open what is not a regular file or a directory: a FIFO, a socket or a
  device of the host is refused before it is opened.
- Reach anything else of the host through the VMM: a confined VMM (the
  hardened mode) may only read below a read-only folder and read and
  write below a writable one, besides its own work directory (Seatbelt on
  macOS, the jail and Landlock on Linux, a grant to the VM's own SID on
  Windows). See `docs/security.md`.

## Snapshots

A VM with shared folders cannot be snapshotted (`docs/snapshots.md`).
