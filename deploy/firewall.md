# Firewall

The bridge host needs these ports open towards the LAN. Without them iPhones
*see* the players via Bonjour but never connect (no request file, no log line).

| Port(s)            | Proto   | Purpose                                                    |
|--------------------|---------|------------------------------------------------------------|
| 5353               | udp     | mDNS (usually already allowed by the `mdns` service)       |
| 319, 320           | udp     | PTP (nqptp)                                                |
| 7100-7119          | tcp     | shairport-sync RTSP, one port per room (`base_port`+index) |
| 6100-6499          | udp     | shairport-sync UDP ranges, 20 per room                     |
| 32768-60999        | tcp+udp | AirPlay 2 dynamic ports (event/data/buffered audio)        |
| 7010               | udp     | speaker retransmit requests (missing audio packets); without it wireless speakers drop out for ~6 s periodically |
| 7099               | tcp     | web server (`http_port`): the speakers fetch covers there and, with `follow_speaker`, report there; other hosts read now playing |
| ephemeral          | udp     | bridge SNTP clock server (one per session, from the same dynamic range) |

The audio itself goes *out* to the speakers' UDP 7020 and needs no inbound rule.

With ufw:

```sh
sudo ufw allow 319:320,5353,6100:6499,7010,32768:60999/udp
sudo ufw allow 7099,7100:7119,32768:60999/tcp
```

With firewalld; `public` is the usual zone, `firewall-cmd --get-active-zones` shows yours:

```sh
sudo firewall-cmd --permanent --zone=public --add-service=mdns
sudo firewall-cmd --permanent --zone=public --add-port=319-320/udp
sudo firewall-cmd --permanent --zone=public --add-port=7100-7119/tcp
sudo firewall-cmd --permanent --zone=public --add-port=6100-6499/udp
sudo firewall-cmd --permanent --zone=public --add-port=32768-60999/tcp
sudo firewall-cmd --permanent --zone=public --add-port=32768-60999/udp
sudo firewall-cmd --permanent --zone=public --add-port=7099/tcp      # covers, reports of the speakers, now playing
sudo firewall-cmd --permanent --zone=public --add-port=7010/udp      # retransmit requests
sudo firewall-cmd --reload
```

If you change `base_port` or `max_rooms`, adjust the ranges:
TCP `base_port` .. `base_port + max_rooms - 1`, UDP `6100` .. `6100 + 20 * max_rooms - 1`.
