# Goshview for Cpak

This private development archive contains a Cpak v3 manifest and its pinned OCI
image. Use the matching Linux architecture, Python 3.11 or later and Cpak
2.14.29 with its matching `cpak-storaged` helper. Use a Wayland session
with slirp4netns available. Extract the tar file and run these commands
inside its folder.

```sh
python3 local.py verify
python3 local.py test
python3 local.py dev --binary goshview
```

The helper verifies the OCI blobs and serves only those files on loopback
port 51847 for the duration of the command. Cpak uses a temporary store.
No public registry, system install or persistent desktop entry is required.
Only use this on a trusted machine. Keep the archive private.
