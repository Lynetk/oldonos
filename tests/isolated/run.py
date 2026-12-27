#!/usr/bin/env python3
"""The whole program against simulated speakers in a network of its own; up to 45 s, no root needed:

    unshare -Urn python3 tests/isolated/run.py OUT_DIR play|crash|trouble|together|native|formats|volume PROGRAM [ARGUMENT ...]

PROGRAM is the bridge without its last arguments, e.g. `target/release/oldonos`. It gets
real packets over a real interface, but nqptp, shairport-sync and avahi-browse are replaced (programs.py). It writes
OUT_DIR/result.json: every command to a speaker, in order, and what each one received. Two programs can be compared by it.
Exit code 1 and a list of what is wrong if a check failed.
"""
import json
import os
import pathlib
import re
import signal
import subprocess
import sys
import time
import urllib.request

import speakers

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
OWN_IP = "10.9.0.1"
NOW_PLAYING = f"http://{OWN_IP}:7099/nowplaying.json"


def sh(command):
    subprocess.run(command, shell=True, check=True)


def set_up_network():
    """-> process id of the speakers, which live behind the other end of a cable (veth)"""
    links = subprocess.run(["ip", "-br", "link"], capture_output=True, text=True, check=True).stdout.split("\n")
    names = {line.split()[0].split("@")[0] for line in links if line}
    if names != {"lo"}:
        sys.exit(f"this is no network of its own: {', '.join(sorted(names))}. Start it with: unshare -Urn")
    ready_r, ready_w = os.pipe()
    go_r, go_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(go_w)
        os.unshare(os.CLONE_NEWNET)
        os.write(ready_w, b"1")
        os.read(go_r, 1)
        sh("ip link set lo up && ip link set speakers up")
        for ip in speakers.IPS:
            sh(f"ip address add {ip}/24 dev speakers")
        sh("ip route add default via 10.9.0.1")
        speakers.main(OUT / "speakers.json")
        os._exit(0)
    os.read(ready_r, 1)
    sh(f"ip link add bridge type veth peer name speakers && ip link set speakers netns {pid} && ip link set lo up && "
       f"ip address add {OWN_IP}/24 dev bridge && ip link set bridge up && ip route add default via 10.9.0.11")
    os.write(go_w, b"1")
    return pid


class Bridge:
    def __init__(self, program, log):
        env = {**os.environ, "PATH": f"{OUT / 'bin'}:{os.environ['PATH']}", "SIMULATION": str(OUT / "sim"),
               "PYTHONPATH": str(ROOT / "src"), "PYTHONUNBUFFERED": "1"}
        self.log = open(OUT / log, "w+")
        self.process = subprocess.Popen([*program, "--data", str(OUT / "data"), "run"], env=env, stdout=self.log,
                                        stderr=subprocess.STDOUT)

    def started(self):
        for room in ("office", "kitchen", "bath"):
            self.wait_for(f"sps-{room}: started")
        time.sleep(1)
        return self

    def wait_for(self, text, times=1, timeout=40):
        end = time.monotonic() + timeout
        while pathlib.Path(self.log.name).read_text().count(text) < times:
            if time.monotonic() > end or self.process.poll() is not None:
                raise SystemExit(f"{text!r} does not appear in {self.log.name}")
            time.sleep(0.05)

    def usage(self):
        """(CPU seconds, resident memory in MB) of the bridge alone"""
        pid = self.process.pid
        cpu = pathlib.Path(f"/proc/{pid}/stat").read_text().rsplit(")")[1].split()
        rss = next(x for x in pathlib.Path(f"/proc/{pid}/status").read_text().split("\n") if x.startswith("VmRSS"))
        return (int(cpu[11]) + int(cpu[12])) / os.sysconf("SC_CLK_TCK"), int(rss.split()[1]) / 1024

    def end(self):
        self.process.send_signal(signal.SIGTERM)
        return self.process.wait(40)


def tell(room, *words):
    with open(OUT / "sim" / room, "a") as f:
        f.write(" ".join(words) + "\n")


def mark(text):
    """Into the list of commands."""
    sock.sendto(text.encode(), (speakers.IPS[0], speakers.MARK_PORT))
    time.sleep(0.05)


def get(url):
    with urllib.request.urlopen(url, timeout=5) as answer:
        return answer.read()


def command(program, *options, seconds=30):
    """-> what a command shows while the service runs, and its exit code; one that does not end is stopped"""
    process = subprocess.Popen([*program, "--data", str(OUT / "data"), *options], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        text, _ = process.communicate(timeout=seconds)
    except subprocess.TimeoutExpired:
        process.terminate()
        text, _ = process.communicate()
    (OUT / f"command{options[0]}.txt").write_text(text)
    return text, process.returncode


def check_commands(program):
    """Office and kitchen play."""
    wrong = []

    def expect(options, texts, code=0, **more):
        out, found = command(program, *options, **more)
        wrong.extend(f"{options}: {text!r} is missing" for text in texts if text not in out)
        if found != code:
            wrong.append(f"{options}: exit code {found}, not {code}")
    expect(["--Status"], ["● playing", "PCM 1.", "Mbit/s", "♪ ", "Bath", "○ ready"])
    expect(["--refresh"], ["● playing", "○ ready"])
    expect(["--log"], ["oldonos", "started, 3 players", "Office", "● playing, started in", "♪ "])
    expect(["--debug"], ["[office] session up", "discovery: asked for", "[user] Office", "sender: Sender { name: \"Some Phone\""], code=-signal.SIGTERM, seconds=2)
    expect(["--run"], ["running already"], code=2)
    expect(["--version"], ["."])
    return wrong


def play(program):
    """Two rooms, volume, next track, a short pause, the end while music plays."""
    out = {}
    bridge = Bridge(program, "log.txt").started()
    cpu, _ = bridge.usage()
    begin = time.monotonic()
    mark("== office plays")
    tell("office", "play")
    time.sleep(5)
    mark("== volume")
    tell("office", "volume", "-15.00,-15.00,-30.00,0.00")
    time.sleep(1.5)
    mark("== kitchen plays, too")
    tell("kitchen", "play")
    time.sleep(5)
    now = json.loads(get(NOW_PLAYING))
    out["cover_bytes"] = len(get(now["office"]["cover_url"]))
    for room in now.values():
        for key in ("updated_at", "position_s", "cover_url"):
            room.pop(key)
    out["now_playing"] = now
    if "oldonos" in pathlib.Path(program[0]).name:
        time.sleep(4)
        out["commands_wrong"] = check_commands(program)
    mark("== office: next track")
    tell("office", "track", "Second Song")
    time.sleep(10)
    mark("== office: short pause")
    tell("office", "stop")
    time.sleep(2)
    tell("office", "play")
    time.sleep(1)
    mark("== kitchen stops")
    tell("kitchen", "stop")
    time.sleep(9.5)
    after, memory = bridge.usage()
    out["cpu_percent"] = round(100 * (after - cpu) / (time.monotonic() - begin), 1)
    out["memory_mb"] = round(memory, 1)
    mark("== the service ends")
    out["exit_code"] = bridge.end()
    tell("office", "stop")
    return out, {"exit_code": 0, "streams": {"Office": 1, "Kitchen": 1}}


def crash(program):
    """The bridge is killed while music plays: the next start gives the speakers back."""
    bridge = Bridge(program, "log.txt").started()
    tell("office", "play")
    time.sleep(5)
    mark("== crash")
    bridge.process.kill()
    bridge.process.wait()
    subprocess.run(["pkill", "-KILL", "-f", str(OUT / "bin")], check=False)
    time.sleep(1)
    mark("== start after the crash")
    bridge = Bridge(program, "log-2.txt").started()
    mark("== office plays")
    tell("office", "play")
    time.sleep(5)
    mark("== end")
    return {"exit_code": bridge.end()}, {"exit_code": 0, "streams": {"Office": 2}}


def trouble(program):
    """Programs end by themselves, and the settings change."""
    bridge = Bridge(program, "log.txt").started()
    tell("office", "play")
    time.sleep(5)
    mark("== the kitchen's shairport-sync ends")
    subprocess.run(["pkill", "-KILL", "-f", str(OUT / "bin/shairport-sync") + ".*kitchen"], check=True)
    bridge.wait_for("sps-kitchen: started", times=2)
    mark("== without the bath, the kitchen renamed")
    set_config(exclude=["Bath"], names={"Kitchen": "Cooking"})
    bridge.wait_for("[bath] removing player")
    bridge.wait_for("sps-kitchen: started", times=3)
    time.sleep(0.5)
    rooms = {k: v["airplay_name"] for k, v in json.loads(get(NOW_PLAYING)).items()}
    mark("== nqptp ends")
    subprocess.run(["pkill", "-KILL", "-f", str(OUT / "bin/nqptp")], check=True)
    out = {"exit_code": bridge.process.wait(40), "rooms": rooms}
    return out, {"exit_code": 1, "streams": {"Office": 1}, "rooms": {"kitchen": "Cooking", "office": "Office Sonos"}}


def together(program):
    """All rooms start at once, as a group: each one needs a helper, and only the TV has no room of its own."""
    bridge = Bridge(program, "log.txt").started()
    rooms = ("office", "kitchen", "bath")
    for room in rooms:
        tell(room, "play")
    for room in rooms:
        bridge.wait_for(f"[{room}] promotion ok")
    time.sleep(4)
    _, memory = bridge.usage()
    status = pathlib.Path(f"/proc/{bridge.process.pid}/status").read_text()
    out = {"memory_mb": round(memory, 1), "locked_kb": int(re.search(r"VmLck:\s+(\d+)", status)[1])}
    for room in rooms:
        tell(room, "stop")
    time.sleep(10)
    out["exit_code"] = bridge.end()
    return out, {"exit_code": 0, "streams": {"Office": 1, "Kitchen": 1, "Bath": 1}}


def native(program):
    """The TV has AirPlay of its own and gets a player nevertheless: it starts after the others and helps nobody."""
    bridge = Bridge(program, "log.txt").started()
    rooms = ("tv", "office", "kitchen", "bath")
    bridge.wait_for("sps-tv: started")
    for room in rooms:
        tell(room, "play")
    for room in rooms:
        bridge.wait_for(f"[{room}] promotion ok")
    time.sleep(2)
    log = pathlib.Path(bridge.log.name).read_text()
    out = {"order": re.findall(r"\[(\w+)\] session up", log)[-1], "tv_helps": "helper TV" in log}
    for room in rooms:
        tell(room, "stop")
    time.sleep(10)
    out["exit_code"] = bridge.end()
    return out, {"exit_code": 0, "order": "tv", "tv_helps": False, "streams": {"Office": 1, "Kitchen": 1, "Bath": 1, "TV": 1}}


def volume(program):
    """The volume is changed at the speaker, then it is paused: the sender hears of it. The speaker is not set to what it has, and goes on."""
    set_config(follow_speaker=True)
    bridge = Bridge(program, "log.txt").started()
    tell("office", "volume", "-15.00,0.00,0.00,0.00")
    tell("office", "play")
    bridge.wait_for("[office] promotion ok")
    time.sleep(3)
    mark("== press Office 42")
    time.sleep(3)
    mark("== press Office 48")
    mark("== press Office 54")
    time.sleep(3)
    mark("== slider")
    tell("office", "volume", "-15.00,0.00,0.00,0.00")
    time.sleep(3)
    mark("== press Office pause")
    time.sleep(11)                              # longer than the grace period
    mark("== press Office pause")               # the next key
    time.sleep(5)
    mark("== end")
    log = pathlib.Path(bridge.log.name).read_text()
    told = re.findall(r"at the speaker: volume Some\((\d+)\) -> Some\((\d+)\)", log)
    out = {"told": [told[0], told[-1][1]] if told else []}      # 48 on the way or not
    tell("office", "stop")
    time.sleep(9)
    out["exit_code"] = bridge.end()
    return out, {"exit_code": 0, "streams": {"Office": 3}, "told": [("30", "42"), "54"],
                 "after_slider": ["Office SetVolume 30", "Office SetMute 0"], "after_press": [], "joins_after_pause": 2}


def set_config(**new):
    settings = OUT / "data" / "config.json"
    changed = {**json.loads(settings.read_text()), **new}
    settings.with_suffix(".new").write_text(json.dumps(changed))
    settings.with_suffix(".new").rename(settings)


def formats(program):
    """Two rooms with different music: each one gets a format that suits its own, also when that changes. Frames of AAC go through as they are."""
    set_config(format="auto")
    bridge = Bridge(program, "log.txt").started()
    for room, source in (("office", "ALAC/44100/S16_LE/2"), ("kitchen", "AAC/48000/F24/2")):
        tell(room, "source", source)
        tell(room, "play")
    for room in ("office", "kitchen"):
        bridge.wait_for(f"[{room}] promotion ok")
    time.sleep(6)
    status, _ = command(program, "--status")
    rows = {room: next(line for line in status.split("\n") if line.startswith(room)) for room in ("Office", "Kitchen")}
    out = {"shown": "ALAC 44.1 kHz, 16 bit   ALAC" in rows["Office"] and "AAC 48 kHz " in rows["Kitchen"] and " unchanged 0." in rows["Kitchen"]}
    tell("office", "source", "AAC/44100/F24/2")
    time.sleep(4)
    tell("office", "source", "ALAC/48000/S24_LE/2")
    time.sleep(4)
    set_config(format="pcm")
    time.sleep(4)
    out["told"] = len(re.findall(r"\[user\] (?:Office|Kitchen).*receives", pathlib.Path(bridge.log.name).read_text()))
    out["exit_code"] = bridge.end()
    if "AAC encoder: found" in pathlib.Path(bridge.log.name).read_text():
        # a piece of ALAC lies between AAC of the bridge's own and that of Apple
        order = {"Office": [6, 3, 6, 3, 6, 1], "Kitchen": [3, 6, 3, 6, 1]}
    else:
        order = {"Office": [6, 3, 6, 1], "Kitchen": [6, 3, 6, 1]}
    return out, {"exit_code": 0, "shown": True, "told": 6, "streams": {"Office": 1, "Kitchen": 1}, "formats": order}


def check(result, expected):
    wrong = []

    def expect(ok, what):
        if not ok:
            wrong.append(what)
    streams = {name: s["streams"] for name, s in result["speakers"].items() if s["streams"]}
    result["streams"] = {name: len(s) for name, s in streams.items()}
    result["formats"] = {name: s[0]["formats"] for name, s in streams.items()}
    if sys.argv[2] == "volume":
        commands = result["commands"]
        at = [commands.index(f"== {name}") for name in ("press Office 42", "slider", "press Office pause", "end")]
        result["after_press"] = [c for c in commands[at[0]:at[1]] if not c.startswith("==")]
        result["after_slider"] = commands[at[1] + 1:at[2]]
        result["joins_after_pause"] = sum(c.startswith("Office SetAVTransportURI x-rincon:") for c in commands[at[2]:at[3]])
    for key, value in expected.items():
        expect(result[key] == value, f"{key}: {result[key]}, not {value}")
    expect(result.get("cover_bytes") != 0, "cover")
    wrong.extend(result.get("commands_wrong", []))
    expect(not list((OUT / "data" / "snap").iterdir()), "snapshots are left")
    if sys.argv[2] not in ("together", "native"):
        expect(not any("TV" in c for c in result["commands"]), "the TV was touched")
    for name, s in result["speakers"].items():
        expect(s["changed"] == {}, f"{name} is not as before: {s['changed']}")
        for stream in s["streams"]:
            expect(stream["least_ahead_ms"] > 100, f"{name}: packets came late")
            expect(stream["gaps"] == 0 or sys.argv[2] == "crash", f"{name}: {stream['gaps']} gaps in the time")
            expect(stream["resent"] == stream["asked_again"], f"{name}: retransmissions")
    if sys.argv[2] == "formats":
        for name, least in (("Kitchen", 600), ("Office", 100)):
            stream = streams[name][0]
            expect(stream["own"] > least and stream["own_missing"] == 0, f"{name}: {stream['own']} of Apple's frames, {stream['own_missing']} gaps")
        return wrong                    # the frames can only be counted in PCM
    # what the bridge says it has dropped to keep its buffer at the right level is no loss
    log = "".join(p.read_text() for p in OUT.glob("log*.txt"))
    dropped = sum(int(n) for n in re.findall(r" end: .*drop=(\d+)B", log)) // 4
    if sys.argv[2] == "crash":          # the killed one could not say what it has dropped
        killed = streams["Office"].pop(0)["missing_frames"]
        expect(killed < 441, f"{killed} frames are missing before the crash")
    missing = sum(stream["missing_frames"] for s in streams.values() for stream in s)
    # what it drops at the very end leaves no gap
    expect(0 <= dropped - missing < 441, f"{missing} frames are missing, {dropped} were dropped")
    return wrong


if __name__ == "__main__":
    if len(sys.argv) < 4 or sys.argv[2] not in ("play", "crash", "trouble", "together", "native", "formats", "volume"):
        sys.exit(__doc__)
    OUT = pathlib.Path(sys.argv[1]).resolve()
    if OUT.exists():
        sys.exit(f"{OUT} exists already")
    for name in ("bin", "sim", "data"):
        (OUT / name).mkdir(parents=True)
    for name in ("nqptp", "shairport-sync", "avahi-browse"):
        (OUT / "bin" / name).symlink_to(HERE / "programs.py")
    settings = {"hooks_dir": str(ROOT / "hooks"), "volume_max": 60, "format": "pcm"}
    if sys.argv[2] == "native":
        settings["native_airplay"] = "bridge"
    (OUT / "data" / "config.json").write_text(json.dumps(settings))
    speakers_pid = set_up_network()
    import socket
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    time.sleep(1)
    try:
        found, expected = globals()[sys.argv[2]](sys.argv[3:])
        time.sleep(0.5)
    finally:
        os.kill(speakers_pid, signal.SIGTERM)
        os.waitpid(speakers_pid, 0)
    found.update(json.loads((OUT / "speakers.json").read_text()))
    (OUT / "result.json").write_text(json.dumps(found, indent=1, ensure_ascii=False))
    problems = check(found, expected)
    print("\n".join(problems) or "ok")
    sys.exit(bool(problems))
