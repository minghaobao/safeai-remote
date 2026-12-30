# safeai-remote: the viewer protocol (version 1)

`safeai-remote` is a RustDesk client without a window. It is a separate program: whoever
starts it sends commands on stdin and reads events on stdout, one JSON object per line.
It ends on `close` or when stdin closes. Licence: AGPL-3.0, like RustDesk itself.

Build: `cargo build --release --bin safeai-remote` (without the `flutter` feature). See
`safeai/README.md` for macOS and Windows.

## Commands

| cmd | fields |
| --- | --- |
| `connect` | `id`, `password`, `server`, `key`, optional `relay`; first and once |
| `shown` | `surface`, `buf`: the picture was copied, the buffer is free |
| `mouse` | `kind` move/down/up, `button` 1 left, 2 right, 4 middle, 8 back, 16 forward; `x`, `y` from 0 to 1 within the picture; `mods` |
| `scroll` | `dx`, `dy`, `precise`, `mods` |
| `key` | `code`: macOS virtual key code, or on Windows the virtual key with the scan code in `scan` (0xE0xx for extended keys); `down`, `caps` |
| `release_keys` | the window lost the keyboard |
| `display` | `index` |
| `quality` | `value`: best, balanced, low |
| `refresh`, `close` | |

`mods`: 1 option, 2 control, 4 shift, 8 command.

## Events

`ready` (`protocol`, `version`), `link` (`secured`, `direct`, `type`), `connected`,
`displays`, `display`, `permission`, `delay`, `cursor` (RGBA in base64), `cursor_id`,
`reconnecting`, `error` (`code`, `text`), and for pictures:

- `surface`: shared memory `shm` with `buffers` pictures one after the other, each
  `height * stride` bytes, BGRA. On macOS a POSIX name: the reader opens it and removes
  the name. On Windows a named file mapping in the session's `Local\` namespace: the reader
  opens it read-only; it goes when both sides have closed it.
- `frame`: buffer `buf` holds a new picture and is not written again until `shown`.

A connection without end-to-end encryption is refused (`insecure`), never offered.

Direct paths: TCP, UDP and IPv6 hole punching are tried together, with the relay as the
fallback (`link.type` says which one won: `TCP`, `UDP`, `IPv6` or `Relay`). UDP and IPv6
need an ID server that passes their fields between the peers; the open-source hbbs 1.1.16
does not (see the SafeAI rustdesk-server fork). WebRTC stays off: its default STUN servers
are third parties.
