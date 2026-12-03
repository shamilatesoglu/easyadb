# easyadb

Pair an Android device for wireless ADB by scanning a QR code in your terminal, then reconnect without ever reading a port number off your phone again.

## Requirements

- Android 11+ with Developer options and Wireless debugging
- Phone and computer on the same network
- [Platform-Tools](https://developer.android.com/tools/releases/platform-tools) with `adb` on `PATH`

## Install

```sh
cargo install easyadb
```

## First time

Plug the phone in over USB and authorise it, then:

```sh
easyadb enable      # turns on Wireless debugging and opens the right Settings screen
```

On the phone choose **Pair device with QR code** and scan the terminal:

```sh
easyadb             # TUI with the QR code
easyadb qr          # same flow, plain text: works in a small pane, over ssh, or in a script
```

Pairing works with the Settings scanner, not the camera app. The code expires after three minutes; pairing itself does not.

## Next time

```sh
easyadb
```

A plain run reconnects a device you paired before. `easyadb` remembers paired devices in `peers.json` and looks up their current connection port, which Android changes on every reboot and Wi-Fi switch — the reason wireless ADB usually feels hard.

Name devices once and you never need an address again:

```sh
easyadb connect pixel        # by device model, mDNS service name, or ip:port
easyadb devices
easyadb doctor               # adb, mDNS discovery, peers, reachability
```

## Pairing without discovery

Some networks block the multicast discovery that finds ports automatically. Copy the pairing dialog on the phone (IP, port and six-digit code) and paste it:

```sh
easyadb pair
# Paste the pairing line from the phone, or IP:PAIRING_PORT, then press Enter:
```

A pasted or typed line may be one line or the whole wrapped dialog. The code can also come from `EASYADB_PAIR_CODE` for scripts. Ports are printed one at a time if you prefer:

```sh
easyadb pair 192.168.1.42:37123 --connect 192.168.1.42:40222
```

The pairing port is in the dialog, the connection port is on the Wireless debugging page, and they differ.

## Commands

| Invocation | Purpose |
|---|---|
| `easyadb` | TUI: QR pairing, devices, reconnect |
| `easyadb qr [--timeout S] [--ascii]` | Headless pairing flow, no TUI |
| `easyadb connect <name\|ip:port>` | Connect by model, service name, or address |
| `easyadb pair [dialog-line\|ip:port] [--connect <name\|ip:port>]` | Pair by code, optionally connecting too |
| `easyadb enable [--serial <S>]` | Enable Wireless debugging over USB |
| `easyadb devices` | Devices known to adb |
| `easyadb doctor` | Diagnostics including remembered peers |
| `easyadb --demo` | Preview the TUI without touching adb |

| Flag or env | Purpose |
|---|---|
| `--adb <path>` / `EASYADB_ADB` | adb binary to use |
| `EASYADB_PEERS` | peer store path, default `~/.config/easyadb/peers.json` |
| `EASYADB_PAIR_CODE` | pairing code, for scripts |

## TUI keys

| Key | Action |
|---|---|
| `↑`/`↓`, `k`/`j` | Select a nearby device (wraps) |
| `Enter` | Connect the selected device |
| `r` | New QR code, to pair another device |
| `?` | Help |
| `q`, `Ctrl+C` | Quit |

## Notes

- Cryptography and host-key storage are handled by `adb`. Pairing secrets go over stdin, never argv, logs, or `peers.json`.
- `peers.json` (mode `0600`) stores a display name, ip, guid, and last known connection port — no secret and no key. Delete it to forget everything easyadb remembers; forget the computer on the phone to revoke the pairing itself.
- Because a remembered peer is enough for `easyadb` to reconnect unattended, a store that another user can write is ignored until you fix its permissions. `easyadb doctor` says when it does. Peer names learned from the network are stripped of field separators and control characters before they are stored or printed.
- QR expiry does not revoke a pairing. Remove pairings on the phone under **Wireless debugging → Paired devices**.
- `easyadb enable` sets `adb_wifi_enabled` with `adb shell settings put` and opens Developer options. It cannot choose the pairing method for you, and OEM Settings screens differ.

## License

MIT
