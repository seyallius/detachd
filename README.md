# detachd
Detach from your terminal, not your workflow.

## Running the daemon

Run Detachd as your normal user; the daemon refuses to run as root.
The daemon commands need `XDG_RUNTIME_DIR`, which a normal login session sets.

```sh
detachd init              # create the data directory and database
detachd run               # foreground, or:
detachd service install   # register the systemd user service
detachd start
detachd status
detachd stop
detachd service remove    # keeps configuration and data
```

## Projects

Remote work is only ever allowed inside directories you register. A subdirectory
belongs to its most specific registered ancestor. These commands need a running
daemon. A directory that does not answer within 2 seconds, such as one on a dead
network mount, is shown as unavailable.

```sh
detachd project add [path] [--name <name>]   # defaults to the current directory
detachd project list
detachd project info <name>
detachd project which [path]                 # which project owns a directory
detachd project rename <name> <new-name>
detachd project disable <name>
detachd project enable <name>
detachd project remove <name>                # keeps the files
```
