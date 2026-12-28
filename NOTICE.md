# Licenses and origin

The bridge (everything in this repository except the files listed below) is under the MIT license, see `LICENSE`.

| Part | License | Relation |
|---|---|---|
| `packaging/patches/nqptp-*.patch`, `packaging/patches/nqptp-late-timeline-test.c` | GPL-2.0-only | changes to and a test compiled with [nqptp](https://github.com/mikebrady/nqptp), Copyright (c) Mike Brady; text: `packaging/licenses/nqptp-GPL-2.0.txt` |
| `packaging/patches/shairport-sync-*.patch` | license of shairport-sync (MIT style) | changes to [shairport-sync](https://github.com/mikebrady/shairport-sync), Copyright (c) James Laird, Mike Brady and others; text: `packaging/licenses/shairport-sync-LICENSES.txt` |

**Linked into the bridge**, fetched by Cargo; for the audio [alac-encoder](https://crates.io/crates/alac-encoder) (MIT or Apache-2.0, after Apple's
ALAC, Apache-2.0). Only for the tests: [fdk-aac](https://crates.io/crates/fdk-aac) (MIT, with Fraunhofer's library).

**Loaded from the system, if it is installed:** the *Fraunhofer FDK AAC Codec Library for Android*, (c) Fraunhofer-Gesellschaft, as Debian
(`libfdk-aac2t64`, non-free) and Alpine (`fdk-aac`) offer it. Not contained here. Its license grants **no patent license**.

**Not in this repository**, fetched and built by the `Dockerfile`: nqptp and shairport-sync, for Alpine also FFmpeg (LGPL-2.1, linked into shairport-sync). They run as programs of
their own; the bridge starts them and reads their pipes and shared memory. shairport-sync contains parts by further authors, listed in
its file `LICENSES`.

**Passing on built packages or images.** Building them for yourself is fine. We pass on only the source, no built
packages and no image. The Debian package `oldonos` contains only the bridge and the free libraries linked into it, with their license texts
(`rust-libraries.txt`, collected by `packaging/crate-licenses.sh`). For the package `oldonos-airplay` and an image these points are open:

- FFmpeg (LGPL-2.1) needs its source and a way to link it anew; not contained yet.
- An image built here contains `fdk-aac` of Alpine; whoever passes it on has to offer its complete source, too.
- nqptp needs its complete source with our patches and the GPL 2, shairport-sync its `LICENSES`: contained, in `/usr/share/oldonos/licenses/`.
- AAC may need a patent license, depending on country and use. None is granted here.

**Protocol.** The native Sonos transport, the helper and the promotion were found by
[AirConnect-Sonos](https://github.com/thomasdye12/AirConnect-Sonos) (MIT, a fork of [AirConnect](https://github.com/philippe44/AirConnect),
(c) Philippe, philippe_44@outlook.com, MIT). The clock and the packets of PCM were written anew in Rust after it; how a packet
names AAC and ALAC is not from there. License: `packaging/licenses/airconnect-MIT.txt`.

This project is not affiliated with, endorsed or supported by Sonos or Apple. Sonos, AirPlay, HomePod and Siri are trademarks of
their owners and only name what the software works with.
