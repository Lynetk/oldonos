#!/usr/bin/env python3
"""Measure the offset between a HomePod and a Sonos room with a microphone (GCC-PHAT).

Requires numpy and `parecord` (PulseAudio/PipeWire) on the measuring machine, and
an active AirPlay session that plays to the HomePod AND the "<Room> Sonos" player
in the same room (music with transients works best).

Method -- ONE recording, so the recorder's start latency cancels out:
  half 1: the Sonos is muted        -> only the HomePod peak
  half 2: the Sonos is unmuted      -> HomePod + Sonos peaks
The bridge captures exactly the PCM it sends (cap/<room>.raw in its data directory, triggered by
cap/<room>.trigger). Each half of the microphone signal is correlated with
the matching section of that reference. Peaks are maxima of the 3 ms-smoothed
correlation (room reverb does not count twice). The HomePod shows a comb of
peaks (~15 ms apart), so only peaks of half 2 that are ABSENT in half 1 count as
the Sonos.

Usage:
  measure_offset.py ROOM --speaker 192.168.1.24 [--data /var/lib/oldonos | --ssh root@bridge --remote-data /var/lib/oldonos]
                    [--seconds 24] [--mic SOURCE]
ROOM is the room key (slug) as shown by `oldonos discover`.
The result suggests a new timing.rooms.<ROOM>.hold_ms for config.json.
"""
import argparse
import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
import urllib.request
import wave

import numpy as np

FS = 44100


class DataDir:
    """Access to the bridge's data directory, locally or via ssh."""

    def __init__(self, local=None, ssh=None, remote=None):
        self.local, self.ssh, self.remote = local, ssh, remote

    def _ssh(self, cmd):
        return subprocess.run(["ssh", self.ssh, cmd], capture_output=True, text=True, timeout=30).stdout

    def write(self, rel, text):
        if self.ssh:
            self._ssh(f"printf '%s\\n' {shlex.quote(text)} > {shlex.quote(os.path.join(self.remote, rel))}")
        else:
            with open(os.path.join(self.local, rel), "w") as f:
                f.write(text + "\n")

    def remove(self, rel):
        if self.ssh:
            self._ssh(f"rm -f {shlex.quote(os.path.join(self.remote, rel))}")
        else:
            try:
                os.unlink(os.path.join(self.local, rel))
            except FileNotFoundError:
                pass

    def read(self, rel):
        if self.ssh:
            return self._ssh(f"cat {shlex.quote(os.path.join(self.remote, rel))} 2>/dev/null")
        try:
            with open(os.path.join(self.local, rel)) as f:
                return f.read()
        except FileNotFoundError:
            return ""

    def fetch(self, rel, dest):
        if self.ssh:
            subprocess.run(["scp", "-q", f"{self.ssh}:{os.path.join(self.remote, rel)}", dest], check=True)
        else:
            with open(os.path.join(self.local, rel), "rb") as s, open(dest, "wb") as d:
                d.write(s.read())


def set_mute(ip, mute):
    body = ('<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>'
            '<u:SetMute xmlns:u="urn:schemas-upnp-org:service:RenderingControl:1"><InstanceID>0</InstanceID>'
            f'<Channel>Master</Channel><DesiredMute>{int(mute)}</DesiredMute></u:SetMute></s:Body></s:Envelope>').encode()
    req = urllib.request.Request(
        f"http://{ip}:1400/MediaRenderer/RenderingControl/Control", data=body,
        headers={"Content-Type": 'text/xml; charset="utf-8"',
                 "SOAPACTION": '"urn:schemas-upnp-org:service:RenderingControl:1#SetMute"'})
    urllib.request.urlopen(req, timeout=4).read()


def gcc_phat(mic, ref):
    n = 1 << int(np.ceil(np.log2(len(mic) + len(ref))))
    R = np.fft.rfft(mic, n) * np.conj(np.fft.rfft(ref, n))
    f = np.fft.rfftfreq(n, 1 / FS)
    R = np.where((f > 150) & (f < 7000), R / (np.abs(R) + 1e-9), 0)
    cc = np.fft.irfft(R, n)
    lags = np.arange(n)
    lags = np.where(lags > n // 2, lags - n, lags)
    return cc, lags


def peaks(cc, lags, lo, hi, k=4, sep=0.015):
    sel = (lags / FS > lo) & (lags / FS < hi)
    lag = lags[sel]
    e = np.abs(cc[sel])
    w = int(0.003 * FS)
    order = np.argsort(lag)
    lag = lag[order]
    env = np.convolve(e[order], np.ones(w) / w, mode="same")
    noise = np.median(env) + 1e-12
    out = []
    for i in np.argsort(env)[::-1]:
        if all(abs(lag[i] / FS - p[0]) > sep for p in out):
            out.append((lag[i] / FS, env[i] / noise))
        if len(out) >= k:
            break
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("room", help="room key (slug), e.g. office")
    ap.add_argument("--speaker", required=True, help="IP of the room's Sonos (muted/unmuted during the test)")
    ap.add_argument("--data", default="/var/lib/oldonos", help="bridge data dir (local or mounted)")
    ap.add_argument("--ssh", help="user@bridge-host: access the data dir via ssh/scp instead")
    ap.add_argument("--remote-data", default="/var/lib/oldonos", help="data dir path on the bridge host (with --ssh)")
    ap.add_argument("--seconds", type=float, default=24.0, help="total recording length")
    ap.add_argument("--mic", help="PulseAudio/PipeWire source name (default: default source)")
    ap.add_argument("--out", default=tempfile.gettempdir(), help="where to keep the recording")
    a = ap.parse_args()

    data = DataDir(a.data, a.ssh, a.remote_data)
    wav = os.path.join(a.out, f"mic-{a.room}.wav")
    ref = os.path.join(a.out, f"ref-{a.room}.raw")
    total = a.seconds

    set_mute(a.speaker, 1)
    time.sleep(0.8)
    data.remove(f"cap/{a.room}.json")
    rec_cmd = ["parecord", f"--rate={FS}", "--channels=1", "--format=s16le", "--file-format=wav", wav]
    if a.mic:
        rec_cmd.insert(1, f"--device={a.mic}")
    rec = subprocess.Popen(rec_cmd)
    try:
        time.sleep(1.0)
        data.write(f"cap/{a.room}.trigger", f"{total:g}")
        time.sleep(total / 2)
        t_toggle = time.time()
        set_mute(a.speaker, 0)
        time.sleep(total / 2 + 3.0)
    finally:
        rec.terminate()
        rec.wait()
    meta = ""
    for _ in range(20):
        meta = data.read(f"cap/{a.room}.json")
        if meta.strip():
            break
        time.sleep(0.5)
    if not meta.strip():
        sys.exit("no capture metadata -- is a session for this room running?")
    meta = json.loads(meta)
    data.fetch(f"cap/{a.room}.raw", ref)

    with wave.open(wav, "rb") as w:
        mic = np.frombuffer(w.readframes(w.getnframes()), dtype="<i2").astype(float)
    with open(ref, "rb") as f:
        r = np.frombuffer(f.read(), dtype="<i2").astype(float).reshape(-1, 2).mean(axis=1)
    tog = t_toggle - meta["t0_wall"]                       # unmute time on the reference timeline (s)
    segs = {"1 HomePod only": (0.5, tog - 0.6), "2 both": (tog + 0.6, len(r) / FS - 0.2)}
    res = {}
    print(f"hold_ms={meta['hold_ms']} lead_ms={meta['lead_ms']}  unmuted at {tog:.2f}s, reference {len(r) / FS:.1f}s")
    for name, (lo, hi) in segs.items():
        rr = np.zeros_like(r)
        i0, i1 = int(lo * FS), int(hi * FS)
        rr[i0:i1] = r[i0:i1]
        cc, lags = gcc_phat(mic, rr)
        # only relative positions matter; the window is generous (start latency unknown but equal)
        res[name] = peaks(cc, lags, -3.0, 3.0)
        print(f"\n[{name}]  reference {lo:.1f}-{hi:.1f}s")
        for d, s in res[name]:
            print(f"   lag {d * 1000:9.1f} ms   strength {s:5.1f}x")
    hp = res["1 HomePod only"][0][0]
    hp_all = [p[0] for p in res["1 HomePod only"]]
    both = res["2 both"]
    near = [p for p in both if abs(p[0] - hp) <= 0.008]
    new = [p for p in both if all(abs(p[0] - h) > 0.008 for h in hp_all)]   # only peaks absent in half 1
    print(f"\nHomePod (half 1): {hp * 1000:.1f} ms; found again in half 2: {'yes' if near else 'NO'}")
    if new:
        so = new[0]
        dlt = (so[0] - hp) * 1000
        print(f"Sonos (half 2):   {so[0] * 1000:.1f} ms  (strength {so[1]:.1f}x)")
        print(f"==> {a.room} is {abs(dlt):.1f} ms {'LATER' if dlt > 0 else 'EARLIER'} than the HomePod")
        print(f"==> suggested timing.rooms.{a.room}.hold_ms: {meta['hold_ms'] - dlt:.0f}")
    else:
        print("No separate Sonos peak (offset below ~8 ms, or the Sonos is too quiet).")


if __name__ == "__main__":
    main()
