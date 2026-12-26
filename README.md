# detachd
Detach from your terminal, not your workflow.

## Running the daemon

```sh
detachd init              # create the data directory and database
detachd run               # foreground, or:
detachd service install   # register the systemd user service
detachd start
detachd status
detachd stop
detachd service remove    # keeps configuration and data
```
