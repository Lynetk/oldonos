# Development

## How it is made

It began as a Python program and was written anew in Rust; some test data still comes from the first one. What Rust is used for:

- one small program without Python; of the system it needs only the C library, and the AAC encoder if there is one
- every room is one thread that owns its state and gets its orders through one mailbox, instead of locks around shared state
- the audio threads go before all others and stay in memory (`realtime.rs`), as far as the system allows it

| Group in `src/` | Contains |
|---|---|
| `speakers/` | finding them, commands, who is in use, remembering and restoring what they were doing |
| `room/` | one room: what AirPlay wants, session, borrowed speaker, promotion, title refresh, volume, watchdog |
| `audio/` | buffer, clock, Apple's own frames, what is sent and when, sending, missing packets, packet formats |
| `report/` | what a user sees: state of the rooms, short log, commands, colours |
| `track/` | title, cover and position, the small web server |
| `service/` | start and end, settings, which rooms run, nqptp and shairport-sync, command line |

One task per file; the first lines of each file say which.

## Build and test

| | |
|---|---|
| Tests | `cargo test`; needs `libfdk-aac.so.2` of the system (Debian `libfdk-aac2t64`, Fedora `fdk-aac-free`, Alpine `fdk-aac`) and a C++ compiler. Without the library exactly one test fails and says so |
| Whole program, in a network of its own | `unshare -Urnpf --mount-proc python3 tests/isolated/run.py OUT_DIR play target/release/oldonos`, also with `crash`, `trouble`, `together`, `native`, `formats` and `volume` |
| Packages | `podman build --network=host --target oldonos -o OUT_DIR .` for Debian, or `./install.sh`; one alone: `--target oldonos-bridge` (without compiling the receiver) or `--target oldonos-airplay` |
| Image | the last stage |
| One program of the receiver alone (Alpine) | `--target alpine-ffmpeg`, `alpine-nqptp` or `alpine-shairport-sync`; what did not change is not built again |
| Newer receiver | add `--build-arg SPS_TAG=X.Y --build-arg NQPTP_TAG=X.Y.Z`; the build stops if a patch no longer fits. `REV` counts up when only a patch changes |

