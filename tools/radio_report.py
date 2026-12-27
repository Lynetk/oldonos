#!/usr/bin/env python3
"""SonosNet radio report: channel, OFDM ANI level, PHY errors per second, link table.

Reads http://<ip>:1400/status/proc/ath_rincon/status twice, 30 s apart (the PHY
error counter counts "since last reading"). Read-only.

Usage: radio_report.py IP ...      (`oldonos discover` lists them)
High ANI levels (up to 9) and thousands of PHY errors per second on every
speaker point to interference, typically a Wi-Fi router on an overlapping
2.4 GHz channel (40 MHz width covers about 4 channels to either side).
"""
import html
import re
import sys
import time
import urllib.request


def status(ip):
    with urllib.request.urlopen(f"http://{ip}:1400/status/proc/ath_rincon/status", timeout=5) as r:
        s = html.unescape(r.read().decode("utf-8", "replace"))
    return re.sub(r"<[^>]+>", "", s)


def main():
    sp = [(ip, ip) for ip in sys.argv[1:]] or sys.exit(__doc__)
    for _, ip in sp:
        try:
            status(ip)                 # reset the "since last reading" counter
        except Exception:  # noqa: BLE001
            pass
    t0 = time.time()
    print(f"reading {len(sp)} speaker(s), waiting 30 s ...", file=sys.stderr)
    time.sleep(30)
    print(f"{'speaker':22} {'ip':16} {'chan':>4} {'ANI':>4} {'PHY err/s':>10}  strongest / weakest active link")
    for name, ip in sp:
        try:
            s = status(ip)
        except Exception as e:  # noqa: BLE001
            print(f"{name:22} {ip:16} error: {e}")
            continue
        ieee = re.search(r"IEEE channel: (\d+)", s)
        ani = re.search(r"OFDM ANI level: (\d+)", s)
        phy = re.search(r"PHY errors since last reading/reset: (\d+)", s)
        links = [(int(a), int(b)) for a, b, st in re.findall(r"FROM (\d+) : TO (\d+) : STP (\d+)", s) if st == "03"]
        lv = sorted(min(a, b) for a, b in links)
        rate = int(phy.group(1)) / (time.time() - t0) if phy else -1
        print(f"{name:22} {ip:16} {ieee.group(1) if ieee else '?':>4} {ani.group(1) if ani else '?':>4} "
              f"{rate:10.0f}  {lv[-1] if lv else '-'} / {lv[0] if lv else '-'}")
    print("\n(wired speakers show no SonosNet link table; '-' is normal for them)")


if __name__ == "__main__":
    main()
