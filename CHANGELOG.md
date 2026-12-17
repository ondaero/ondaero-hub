# Changelog

## 0.7.0

- The hub is written in Rust: one static program, no Python to install. The protocol, the database and the
  certificate are the same, so devices keep their tokens and pins, and the Python hub can still take over the data.
- `ondaero-hub devices` lists the devices in the database; `ONDAERO_HUB_BIND` picks one address to listen on.
- A device removed from the hub sees close code 4001 on every system; a device's name is no longer emptied in the
  database by a rename to nothing.
- The Docker image holds only the program; the systemd unit is stricter.

## 0.6.0

- Devices join with a one-time code shown as a QR code and the yes of a device already in; the shared setup token
  is gone (kept only while devices move from protocol 1).
- TLS with the hub's own certificate, pinned by every device; joining proves both sides saw the same one.
- Hubs are found on the local network.
- Owners and members; removing a device ends its access at once; renaming.
- Commands carry ids and reach only devices that run them; devices say what they are and which version they run.
- The hub's own notes are in English with a code, so each device words them in its language.
- A total limit on stored files and an hourly clean-up; a clock running ahead no longer locks a task.
- Docker Compose and a systemd unit that needs no user of its own.
