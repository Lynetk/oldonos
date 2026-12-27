#!/usr/bin/env python3
"""In place of nqptp, shairport-sync and avahi-browse, depending on the name it is started with.

shairport-sync does what it reads line by line from the file $SIMULATION/<room>: play, stop, track TITLE, volume VALUES, source FORMAT. The left channel
counts the frames (1..30000), so that the speaker notices when one is missing. With AAC as the source it also hands numbered frames of AAC on, as Apple's.
"""
import array
import base64
import os
import pathlib
import re
import struct
import subprocess
import sys
import threading
import time

FIXTURES = pathlib.Path(__file__).resolve().parents[2] / "tests" / "fixtures"
CHUNK = 352


def item(kind, code, text=""):
    data = text.encode()
    body = f'\n<data encoding="base64">\n{base64.b64encode(data).decode()}</data>' if data else ""
    return f"<item><type>{kind.encode().hex()}</type><code>{code.encode().hex()}</code><length>{len(data)}</length>{body}</item>\n"


class Shairport:
    def __init__(self, conf):
        text = pathlib.Path(conf).read_text()
        self.audio, self.meta = (re.search(rf'\b{key} = "(\S+\.pipe)"', text)[1] for key in ("name", "pipe_name"))
        self.begin, self.end = (re.search(rf'{key}\s*= "(.*)"', text)[1]
                                for key in ("run_this_before_play_begins", "run_this_after_play_ends"))
        self.playing = False
        self.count = 0
        self.rate = None                       # of AAC
        os.mkfifo(os.environ["VOLUME_PIPE"]) if not os.path.exists(os.environ["VOLUME_PIPE"]) else None
        threading.Thread(target=self.follow_speaker, daemon=True).start()

    def tell(self, text):
        with open(self.meta, "w") as f:
            f.write(text)

    def follow_speaker(self):
        """The volume was changed at the speaker: the sender is told, and it is reported like any other."""
        with os.fdopen(os.open(os.environ["VOLUME_PIPE"], os.O_RDWR)) as f:
            while line := f.readline():
                if line == "pause\n":           # the phone stays connected: nothing else is reported
                    self.playing = False
                    continue
                if line == "play\n":
                    self.playing = True
                    threading.Thread(target=self.play).start()
                    continue
                self.tell(item("ssnc", "pvol", f"{float(line):.2f},0.00,0.00,0.00"))

    def hand_on(self):
        """Frames of AAC, 0.8 s before they are to be played"""
        ssrc = {44100: 0x16000000, 48000: 0x17000000}
        begin, number = time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW) + 800_000_000, 0
        with open(os.environ["FRAMES_PIPE"], "wb", buffering=0) as f:
            while self.playing and self.rate:
                play_at = begin + number * 1024 * 1_000_000_000 // self.rate
                data = struct.pack("!I", number) + b"as it is" + bytes([number % 255 + 1]) * 600
                f.write(struct.pack("!IIIIQ", 20 + len(data), 0, number * 1024, ssrc[self.rate], play_at) + data)
                number += 1
                time.sleep(max(0, (play_at - time.clock_gettime_ns(time.CLOCK_MONOTONIC_RAW)) / 1e9 - 0.8))
            f.write(struct.pack("!IIIIQ", 20, 1, 0, 0, 0))

    def play(self):
        if self.rate:
            threading.Thread(target=self.hand_on).start()
        begin, sent = time.monotonic(), 0
        with open(self.audio, "wb") as f:
            while self.playing:
                samples = array.array("h")
                for _ in range(CHUNK):
                    samples.extend((self.count % 30000 + 1, 7))
                    self.count += 1
                f.write(samples.tobytes())
                f.flush()
                sent += CHUNK
                time.sleep(max(0, begin + sent / 44100 - time.monotonic()))

    def obey(self, line):
        order, _, rest = line.partition(" ")
        if order == "play":
            self.tell(item("ssnc", "snam", "Some Phone") + item("ssnc", "cmod", "iPhone1,1") + item("ssnc", "clip", "10.9.0.99"))
            subprocess.run([self.begin], check=True)
            self.tell((FIXTURES / "shairport_metadata.xml").read_text())
            self.playing = True
            threading.Thread(target=self.play).start()
        elif order == "stop":
            self.playing = False
            time.sleep(0.05)
            subprocess.run([self.end], check=True)
        elif order == "track":
            self.tell(item("ssnc", "mdst") + item("core", "minm", rest) + item("ssnc", "mden"))
        elif order == "source":
            self.tell(item("ssnc", "sdsc", rest))
            codec, rate, *_ = rest.split("/")
            before, self.rate = self.rate, int(rate) if codec == "AAC" else None
            if self.playing and self.rate and self.rate != before:
                threading.Thread(target=self.hand_on).start()
        elif order == "volume":
            self.tell(item("ssnc", "pvol", rest))

    def run(self):
        print("simulated shairport-sync", flush=True)
        orders = pathlib.Path(os.environ["SIMULATION"], os.environ["ROOM"])
        orders.touch()
        with open(orders) as f:
            f.seek(0, os.SEEK_END)
            while True:
                if line := f.readline():
                    self.obey(line.strip())
                else:
                    time.sleep(0.02)


name = os.path.basename(sys.argv[0])
if name == "shairport-sync":
    Shairport(sys.argv[-1]).run()
elif name == "avahi-browse":
    print("=;eth0;IPv4;TV;_airplay._tcp;local;Sonos-00000000D01.local;10.9.0.14;7000;\"features=0x1\"")
else:
    time.sleep(3600)
