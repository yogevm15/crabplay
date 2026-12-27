# dlna fixtures

What three UPnP media renderers answered on 2026-12-27: Kodi 20.5,
gmediarender 0.1 and Rygel 0.42.5, all from Ubuntu 24.04. The address and the
unique names are replaced by fakes.

- `*.ssdp`: to an `M-SEARCH` for `MediaRenderer:1`.
- `*.xml`: their description.
- `*-formats.txt`: the `Sink` of `GetProtocolInfo`.
