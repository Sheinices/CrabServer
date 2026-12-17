# Mobile socket binding

The mobile crate patches librqbit-dualstack-sockets 0.7.0 from crates.io
(commit e2f221ca745c25c7790abb593ed260ce5a499fa1, Apache-2.0).
The release archive has SHA-256
`f7189f1ff66ca75055137a38b062ba7df9691d071b7172e5090997c62eb4b4de`.

The crate's original Cargo.toml, license, README and source are included.
In `src/bind_device.rs` and its test the existing interface-index implementation
now covers all Apple targets. Like macOS, iOS exposes IP_BOUND_IF through
socket2. The name-based SO_BINDTODEVICE branch is unavailable there.
The main server continues to use the published package.
