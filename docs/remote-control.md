# Optional local remote control

The desktop player and the Fedora/Arch defaults do not build this feature. With
a feature-enabled binary, the normal desktop invocation still starts no network
listener. Remote control must be enabled when launching the first player instance.

```sh
cargo build --release --locked -p ddb-app --features remote-api
(umask 077; openssl rand -hex 32 > deadbeef-remote.token)
target/release/deadbeef-rs --remote-api --remote-token-file deadbeef-remote.token
```

Open `http://127.0.0.1:8787/` on that machine and enter the token. The player
serves only the built-in page and script, verifies the numeric Host and same
Origin on WebSocket upgrades, then requests the token before any playback data
or action. The page uses memory only, not URLs, saved browser storage, or cookies.
Controls are limited to state, play/pause/stop, prev/next and an available seek.
No playlist URI, metadata, import, filesystem command or shell action is exposed.

Optional `--remote-bind 192.168.1.3:8787` (substitute your player's private LAN
address) allows another device on a trusted isolated local network to use the
same interface. Wildcards and public addresses are rejected. This service does
not provide TLS: the token and playback control are not confidential on an
untrusted network. Keep it on loopback or use a trusted, isolated network
interface; do not forward its port to the internet. Replace the token and
restart the player if it may have been exposed.

The listener and connections are bounded and stop with the player. The default
build explicitly rejects `--remote-api` rather than ignoring it. Normal local
IPC and the audio rendering thread are not used as network servers.
