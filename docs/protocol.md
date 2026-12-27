# What is known about the speakers

Only what the bridge needs to work with them. How sure it is: **[C]** confirmed on real speakers (Sonos S2, software 86.11, December 2026) ·
**[D]** documented by [AirConnect-Sonos](https://github.com/thomasdye12/AirConnect-Sonos) or by Sonos ·
**[G]** guessed.

Byte layouts are in the code: `src/audio/protocol.rs` (audio, clock) and `src/audio/retransmit.rs` (missing packets).

## Audio, UDP 7020

- PCM packets of 251 frames, stamped with their playout time in the clock the bridge hands out. [D] [C]
- The packet id counts through 32 bits. With only 16 bits the speaker dropped out every 373 s. [C]
- A jump of the timestamps can silence the speaker until the next session. [C]
- **Paused by its button, a speaker closes UDP 7020** and answers with ICMP "port unreachable". It goes on asking for the time and can report
  `PLAYING`, but takes no audio until it has joined a helper anew. An event of `AVTransport` (`PAUSED_PLAYBACK`) reports the button. [C]
- A host on Wi-Fi, which answered questions for the time after 3 to 112 ms, could not start a speaker; a wired one could at once. [C]

### Formats

- The format may change without a gap: PCM, AAC-LC (44.1 and 48 kHz), ALAC (44.1 kHz with 16 bit, 48 kHz with 16 and 24 bit). [C]
- The bridge fills the last packet of every PCM and ALAC record with zeros (not sent), so a lost packet harms one record only. AAC frames follow
  each other without a gap.
- AAC needs the frame before as a run-up, with all of it cut off. ALAC frames shorter than 4096 samples (Apple's have 352) play, too, if they say
  their length in their header. [C]

## Clock, SNTP to the port named in the TransportSettings

- Replies use the standard NTP fraction. [C]
- The speaker asks every 0.5 s until it is in step, then every 2 s. [C]

## Missing packets, UDP 7010

- One request lists up to 32 ids, a larger gap comes as several requests at once. [C]
- It asks only when packets arrive again, within one or two packets after the hole, and sometimes for the next packet, which has not been sent
  yet. [C]
- The bridge sends them again in groups of 8, 25 ms apart.

## Radio

- SonosNet connects speakers through others; which one relays for which: `/status/showstp`, shown by `oldonos --network`. In
  `/status/proc/ath_rincon/status`, `FROM` is how well a speaker hears the other one, `TO` how well it is heard. [C]
- Unicast streams are passed on once each: three rooms behind one speaker are three streams over its radio. [C]
- Sonos wants a wired speaker at the main router of a Wi-Fi mesh, not at one of its other nodes, and supports no wireless range extenders
  ([requirements](https://support.sonos.com/en-us/article/sonos-system-requirements)). [D] A speaker on the cable of a repeater lost 1 to 2 % in
  holes of up to 0.8 s, without the cable nothing. [C]
- A computer on Wi-Fi that sends to two speakers can congest the whole radio network after 40 to 80 s. [C]
- **A relaying speaker that starts AirPlay itself** together with the rooms makes the way behind it slow for 3 to 14 s. Borrowed as a helper at
  that moment, it cost hundreds to thousands of repeated packets, so it is the last choice. Once all speakers and many Wi-Fi devices were
  unreachable for six minutes. [C] Sending everything again probably made it worse [G], hence the limit of 320 packets per second and the
  emergency brake.

## Is the speaker really playing?

- `GetTransportInfo` does not tell: speakers that hung for three minutes reported `PLAYING`. [C]
- What tells: it asks for the time, and it does not ask for one and the same packet over and over. [C]
- `BootSeq` in `GetZoneGroupState` counts the starts of the Sonos software. Speakers that got no audio for three minutes restarted it. [C]
- After a power cut a speaker was back after 44 s; it refused to join a helper (501) for some seconds more. [C]

## Becoming its own coordinator (promotion)

- `BecomeGroupCoordinator` needs the header `x-sonos-clone-gc: 1`. [D] [C]
- The first join needs a real, second Sonos as helper; the bridge cannot stand in for one. Without a helper there is no sound. [C]
- The last field of the TransportSettings is a source id. With the UUID of a speaker that has the AudioIn service (Play:5; not Play:3 or
  Playbar) the speaker reports `PLAYING`, without one it plays but reports `PAUSED_PLAYBACK`. [C]
- `Play` afterwards ends the stream: the speaker then tries to fetch the source itself. [C]
- Title and cover are only taken with the promotion; a new URI while the stream runs is refused (UPnP error 402). A repeated promotion is
  refused now and then, too; the stream goes on. Repeating it leaves volume and mute alone. [C]
- A speaker that is playing also works as helper and plays on. Several rooms can share one. [C]
- The promotion need not wait: it was accepted 0 to 1 s after the join. The bridge waits 3 s, title and cover are known by then. [C]
- **A bonded Sub** stays in the group and needs the time and the same packets as its room. After the promotion or a pause it can be missing in the
  group for a while, so the bridge reads the bonded speakers from `ChannelMapSet`/`HTSatChanMapSet`. `PLAYING` says nothing about a Sub. [C]
- Stereo pairs and surrounds are untested here. AirConnect-Sonos found that the right speaker of a pair can stay with the helper after the
  promotion, and lets it join its partner once more before it releases the helper. [D]

## Buttons, and the way back to the sender

- The speaker offers `Set, Stop, Play` for our stream (`CurrentTransportActions`), no next song. [C]
- A speaker that "plays" the silence of a paused sender does report the button. A report can get lost. [C]
- An iPhone obeys the pause within 0.4 s, but stays connected for about 10 s. A play 8.5 s after that made it connect and play again. [C]
- shairport-sync 5.9 can send volume, play and pause through the event channel of the AirPlay 2 session (`remote/remote.c`). Upstream, only
  D-Bus, MPRIS and MQTT can call this, and our build has none of them, hence our patches.

## AirPlay group with other devices

- The best clock of the group becomes the PTP master: a HomePod or a newer Sonos before the iPhone. With a newer Sonos as master the iPhone
  often goes silent, and the Sonos sends its Follow_Ups to this host itself. [C]
- Three times all rooms were stopped together 8 to 9 s after they had taken over a new master; the end came from the AirPlay session. [C]
- Name and model of the sender are no proof of where the music comes from: in a group they can be those of another device. [C]
- The title can be empty for some seconds between two songs, and the rooms get a new one up to 9 s apart. [C]

## Home Assistant

The Sonos integration shows every `x-rincon-stream:` as "Line-in" and never reads title or cover. The Music Assistant players show them, and so
do the bridge's own HTTP pages. [C]
