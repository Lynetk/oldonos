"""Simulated speakers: answer the search and the commands, follow the clock, receive the audio and check it."""
import http.client
import http.server
import json
import re
import signal
import socket
import socketserver
import struct
import threading
import time
from xml.sax.saxutils import escape, unescape

MARK_PORT = 9999
#        name       ip           end of the uuid  model      line-in
MODELS = [("Office", "10.9.0.11", "0A01", "Play:1", False), ("Kitchen", "10.9.0.12", "0B01", "Play:3", False),
          ("Bath", "10.9.0.13", "0C01", "Play:1", False), ("TV", "10.9.0.14", "0D01", "Beam", True)]
SUB_IP, SUB_UUID = "10.9.0.15", "RINCON_00000000" + "0A0201400"
IPS = [m[1] for m in MODELS] + [SUB_IP]
START = {"CurrentMute": "0", "CurrentVolume": "25", "CurrentTransportState": "STOPPED", "CurrentURIMetaData": "<meta/>"}

lock = threading.RLock()
commands = []
speakers = {}


class Stream:
    """What a speaker received between joining and the end of a session."""

    def __init__(self):
        self.ids, self.audio, self.ahead, self.asked, self.resent = {}, {}, [], set(), set()
        self.blocks = {}                       # what is in each packet, and where the first record begins
        self.at = 0                            # when the last record that begins is played, s

    def formats(self):
        """The formats in their order, and how many records do not follow the one before without a gap"""
        ids = sorted(self.blocks)
        stream, records, at = b"".join(self.blocks[pid][1] for pid in ids), {}, self.blocks[ids[0]][0]
        while at + 16 < len(stream):
            codec, _, length, sec, usec, _ = struct.unpack("!BBHIII", stream[at:at + 16])
            records[at] = codec, sec * 1000000 + usec, stream[at + 16:at + 24], stream[at + 24:at + 16 + length]
            at += 16 + length
        gaps = sum(begins != 0xffff and i * 1024 + begins not in records for i, (begins, _) in enumerate(self.blocks[pid] for pid in ids))
        for (codec, begin, what, _), (_, end, _, _) in zip(list(records.values()), list(records.values())[1:]):
            cut, second = struct.unpack("!HH", what[:4])        # AAC: number of the rate, ALAC: the rate
            samples = 251 if codec == 1 else {3: 1024, 6: 4096}[codec] - (cut & 0xfff)
            rate = 48000 if codec == 3 and second == 3 or codec == 6 and second == 48000 else 44100
            # Apple's own frames may move by 10 us each, and half a sample where they meet the others
            gaps += abs(end - begin - samples * 1000000 / rate) > 25
        self.own = [int.from_bytes(data[:4], "big") for codec, _, _, data in records.values() if data[4:12] == b"as it is"]
        order = [codec for codec, *_ in records.values()]
        return [codec for i, codec in enumerate(order) if i == 0 or codec != order[i - 1]], gaps

    def result(self):
        formats, gaps = self.formats()
        frames = b"".join(self.audio[pid] for pid in sorted(self.audio))
        left = [x for x in struct.unpack(f"<{len(frames) // 2}h", frames)[::2] if x]
        # programs.py counts the frames: 1..30000, over and over
        steps = [(b - a) % 30000 for a, b in zip(left, left[1:])]
        ids = sorted(self.ids)
        asked = {pid for pid in self.asked if pid < ids[-1]}  # after the last packet the bridge stopped and answers no more
        return {"packets": len(ids), "missing_packets": ids[-1] - ids[0] + 1 - len(ids), "frames": len(left) // 44100,
                "missing_frames": sum(s - 1 for s in steps if s != 1), "least_ahead_ms": round(min(self.ahead)),
                "formats": formats, "own": len(self.own), "own_missing": sum(b - a != 1 for a, b in zip(self.own, self.own[1:])), "gaps": gaps, "asked_again": len(asked), "resent": len(self.resent & asked)}


class Speaker:
    def __init__(self, name, ip, end, model, line_in):
        self.name, self.ip, self.model, self.line_in = name, ip, model, line_in
        self.uuid = f"RINCON_00000000{end}01400"
        self.group = self.uuid
        self.values = {"CurrentURI": f"x-rincon-queue:{self.uuid}#0", **START}
        self.before = dict(self.values)
        self.clock = None                      # address of the bridge's clock
        self.offset = None                     # its time minus ours, s
        self.streams = []
        self.deaf = False                      # since it was paused by its button
        self.told = {}                         # where changes are reported, by service
        self.lost = 0
        self.udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.udp.bind((ip, 7020))
        self.ask = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.ask.bind((ip, 0))
        self.ask.settimeout(0.5)
        for work in (self.receive, self.follow_clock):
            threading.Thread(target=work, daemon=True).start()

    # ---- clock ----

    def follow_clock(self):
        while True:
            time.sleep(0.3)
            if not self.clock or self.values["CurrentTransportState"] == "PAUSED_PLAYBACK" and self.told:   # as a Play:1 does in a pause
                continue
            begin = time.monotonic()
            stamp = struct.pack("!d", begin)
            try:
                self.ask.sendto(b"\x1b" + bytes(39) + stamp, self.clock)
                answer = self.ask.recv(100)
            except OSError:
                continue
            end = time.monotonic()
            if answer[24:32] == stamp:
                sec, fraction = struct.unpack("!II", answer[40:48])
                self.offset = sec - 2208988800 + fraction / 2**32 - (begin + end) / 2

    # ---- audio ----

    def receive(self):
        while True:
            data, source = self.udp.recvfrom(2000)
            now = time.monotonic()
            pid, kind, begins = struct.unpack("!IHH", data[:8])
            assert kind == 0x0300 and (begins < 1024 or begins == 0xffff) and len(data) <= 1032
            data = data.ljust(1032, b"\0")
            with lock:
                if not self.streams or self.deaf:
                    continue
                s = self.streams[-1]
                self.lost += 1
                if self.lost % 400 == 0 and pid not in s.ids:        # this one got lost: ask for it again
                    s.asked.add(pid)
                    request = struct.pack("!III", 0, 0x03200000, 4) + struct.pack("!I", pid)
                    self.ask.sendto(request.ljust(1032, b"\0"), (source[0], 7010))
                    continue
                s.blocks[pid] = begins, data[8:]
                if begins <= 1024 - 16 and pid not in s.asked:
                    codec, _, _, sec, usec, _ = struct.unpack("!BBHIII", data[8 + begins:24 + begins])
                    s.at = sec + usec / 1e6
                    assert codec in (3, 6) or data[8:12] + data[24:28] == bytes.fromhex("010003f00210ac44")
                if pid in s.asked:
                    s.resent.add(pid)
                elif self.offset is not None:
                    s.ahead.append((s.at - now - self.offset) * 1000)
                s.ids[pid] = True
                if data[8:12] == bytes.fromhex("010003f0") and begins == 0:
                    s.audio[pid] = data[28:]

    # ---- volume ----

    def report(self):
        """An event, as after every change"""
        if "RenderingControl" in self.told:
            values = (("Volume", self.values["CurrentVolume"]), ("Mute", self.values["CurrentMute"]))
            change = "".join(f'<{name} channel="Master" val="{value}"/>' for name, value in values)
            self.send_event(self.told["RenderingControl"], change)
        if "AVTransport" in self.told:
            self.send_event(self.told["AVTransport"], f'<TransportState val="{self.values["CurrentTransportState"]}"/>')

    def send_event(self, told, change):
        body = f"<e:propertyset><LastChange>{escape(f'<Event>{change}</Event>', {chr(34): '&quot;'})}</LastChange></e:propertyset>"
        threading.Thread(target=self.post, args=(told, body)).start()

    def post(self, told, body):
        host, path = re.fullmatch(r"<http://([^/]+)(/.*)>", told).groups()
        connection = http.client.HTTPConnection(host, timeout=2, source_address=(self.ip, 0))
        connection.request("NOTIFY", path, body, {"SEQ": "0"})
        connection.getresponse().read()

    def press(self, volume):
        """Somebody at the speaker"""
        if volume == "pause":                  # a second press is not reported
            if self.values["CurrentTransportState"] == "PAUSED_PLAYBACK":
                return
            self.values["CurrentTransportState"], self.deaf = "PAUSED_PLAYBACK", True
        else:
            self.values["CurrentVolume"] = volume
        self.report()

    # ---- commands ----

    def answer(self, name, args):
        if name == "GetZoneGroupState":
            return f"<ZoneGroupState>{escape(topology())}</ZoneGroupState>"
        if name.startswith("Get"):
            return "".join(f"<{k}>{escape(v)}</{k}>" for k, v in self.values.items())
        shown = {"RemoveMember": "MemberID", "SetMute": "DesiredMute", "SetVolume": "DesiredVolume",
                 "SetAVTransportURI": "CurrentURI", "ChangeTransportSettings": "NewTransportSettings"}.get(name)
        value = args.get(shown, "") if shown else ""
        if name == "BecomeGroupCoordinator":
            value = json.dumps(args, ensure_ascii=False)
        value = re.sub(r"(:7000:7010:)\d+", r"\1PORT", value)
        commands.append(f"{self.name} {name} {value}".strip())
        uuid = next((u for u in args.get("CurrentURI", "").split(":")[1:] if name == "SetAVTransportURI"), None)
        if name == "SetAVTransportURI":
            self.values.update(CurrentURI=args["CurrentURI"], CurrentURIMetaData=args["CurrentURIMetaData"])
            if args["CurrentURI"].startswith("x-rincon:"):
                self.group = uuid
            elif not args["CurrentURI"].startswith("x-rincon-stream"):
                self.clock = self.offset = None
        elif name == "SetMute":
            self.values["CurrentMute"] = args["DesiredMute"]
            self.report()
        elif name == "SetVolume":
            self.values["CurrentVolume"] = args["DesiredVolume"]
            self.report()
        elif name == "Stop":
            self.values["CurrentTransportState"] = "STOPPED"
        elif name == "BecomeCoordinatorOfStandaloneGroup":
            self.group = self.uuid
        elif name == "RemoveMember":
            next(s for s in speakers.values() if s.uuid == args["MemberID"]).group = args["MemberID"]
        elif name in ("ChangeTransportSettings", "BecomeGroupCoordinator"):
            _, sender, _ = args.get("NewTransportSettings", args.get("TransportSettings")).split(",")
            ip, _, _, port = sender.split(":")
            self.clock = (ip, int(port))
            if name == "ChangeTransportSettings":
                self.streams.append(Stream())
                self.deaf = False
            else:
                self.group = self.uuid
                self.values.update(CurrentURI=args["CurrentURI"], CurrentTransportState="PLAYING")
                self.report()
        else:
            raise KeyError(name)
        return ""


def member(name, ip, uuid, more=""):
    return (f'<ZoneGroupMember UUID="{uuid}" Location="http://{ip}:1400/xml/device_description.xml" ZoneName="{name}" '
            f'BootSeq="7" {more}/>')


def topology():
    out = "<ZoneGroupState><ZoneGroups>"
    for s in speakers.values():
        members = "".join(member(m.name, m.ip, m.uuid) + (member(m.name, SUB_IP, SUB_UUID, 'Invisible="1"')
                                                          if m.name == "Office" else "")
                          for m in speakers.values() if m.group == s.uuid)
        if members:
            out += f'<ZoneGroup Coordinator="{s.uuid}" ID="{s.uuid}:1">{members}</ZoneGroup>'
    return out + "</ZoneGroups></ZoneGroupState>"


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        s = speakers.get(self.server.server_address[0])
        assert self.path == "/xml/device_description.xml", self.path
        model, line_in = (s.model, s.line_in) if s else ("Sub", False)
        text = (f"<root><device><modelNumber>S1</modelNumber><modelName>Sonos {model}</modelName>"
                f"{'<serviceType>urn:schemas-upnp-org:service:AudioIn:1</serviceType>' if line_in else ''}"
                "</device></root>").encode()
        self.send_response(200)
        self.send_header("Transfer-Encoding", "chunked")        # as the real ones
        self.send_header("Connection", "close")
        self.end_headers()
        for i in range(0, len(text), 50):
            self.wfile.write(b"%x\r\n%s\r\n" % (len(text[i:i + 50]), text[i:i + 50]))
        self.wfile.write(b"0\r\n\r\n")
        self.close_connection = True

    def do_SUBSCRIBE(self):
        with lock:
            speaker = speakers[self.server.server_address[0]]
            commands.append(f"{speaker.name} SUBSCRIBE {self.path}")
            speaker.told[self.path.split("/")[2]] = self.headers["CALLBACK"]
            speaker.report()
        self.send_response(200)
        self.send_header("SID", f"uuid:{speaker.uuid}_sub1")
        self.send_header("Content-Length", "0")
        self.end_headers()                      # and it keeps the connection

    def do_POST(self):
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        name = self.headers["SOAPACTION"].strip('"').split("#")[1]
        args = {k: unescape(v, {"&quot;": '"', "&apos;": "'", "&#39;": "'", "&#x27;": "'"})
                for k, v in re.findall(r"<([A-Za-z]+)>([^<]*)</\1>", body)}
        with lock:
            answer = speakers[self.server.server_address[0]].answer(name, args)
        text = f"<s:Envelope><s:Body><u:{name}Response>{answer}</u:{name}Response></s:Body></s:Envelope>".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(text)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(text)
        self.close_connection = True


class Server(http.server.ThreadingHTTPServer):
    def server_bind(self):                      # without asking for a name: here is no DNS, and that takes long
        socketserver.TCPServer.server_bind(self)


def answer_search():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("", 1900))
    group = socket.inet_aton("239.255.255.250") + socket.inet_aton(IPS[0])
    sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, group)
    while True:
        data, source = sock.recvfrom(2000)
        if b"M-SEARCH" in data and b"ZonePlayer" in data:
            sock.sendto(f"HTTP/1.1 200 OK\r\nLOCATION: http://{IPS[1]}:1400/xml/device_description.xml\r\n"
                        "ST: urn:schemas-upnp-org:device:ZonePlayer:1\r\nSERVER: Linux Sonos/1\r\n\r\n".encode(), source)


def collect_marks():
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind((IPS[0], MARK_PORT))
    while True:
        text = sock.recv(200).decode()
        with lock:
            commands.append(text)
            if text.startswith("== press "):
                name, volume = text.split()[2:]
                next(s for s in speakers.values() if s.name == name).press(volume)


def main(out):
    speakers.update((m[1], Speaker(*m)) for m in MODELS)
    for ip in IPS:
        server = Server((ip, 1400), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
    for work in (answer_search, collect_marks):
        threading.Thread(target=work, daemon=True).start()
    done = threading.Event()
    signal.signal(signal.SIGTERM, lambda *_: done.set())
    done.wait()
    with lock:
        found = {s.name: {"changed": {k: v for k, v in s.values.items() if v != s.before[k]}
                          | ({} if s.group == s.uuid else {"group": s.group}),
                          "streams": [x.result() for x in s.streams if x.ids]} for s in speakers.values()}
        out.write_text(json.dumps({"commands": commands, "speakers": found}))
