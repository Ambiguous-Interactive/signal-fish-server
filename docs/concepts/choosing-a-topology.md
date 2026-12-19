# Choose a Session Topology

A protocol v3 room sends its game data in one of three ways: through the server relay, through a host
peer, or directly between all peers. This page tells you which one to use, and what each one costs.
For how the server selects a plan, see
[Handoff and Topologies](../architecture/handoff-and-topologies.md).

## Recommendation

| Room size | Recommended session | Why |
| --- | --- | --- |
| 2 to 8 players | `mesh` over `webrtc` | The players' game data does not go through the server. Each player uploads one copy to each peer, which is small at this size. |
| More than 8 players | `host` over `webrtc` | Each player has one peer connection, to the host. Only the host's upload grows with the room. |
| A game that needs server limits or hidden addresses | `relay` | See [What a direct path loses](#what-a-direct-path-loses). |

The server already tries peer-to-peer first. By default, `session.default_topology` is `mesh` and
`session.enable_webrtc` is `true` (see [Configuration](../configuration.md)). But a room gets a
`mesh` or `host` plan only when **every** member advertises that topology and the `webrtc`
transport. So the choice is in the client: a client that advertises `mesh` and `webrtc` must have a
WebRTC data channel.

To pin one game to a topology, use `session.game_topology_mappings`, for example
`{"BoardGame": "relay"}`. The mapping is a ceiling: the server never selects a richer topology for
that game.

## Client upload in a mesh

In a full mesh, each player sends one copy of each message to each peer. At about 2.6 KB/s per
player (captured browser play with the game-data codecs on), the upload of one player is:

| Players | Copies per message | Upload per player |
| --- | --- | --- |
| 2 | 1 | 0.02 Mbit/s |
| 8 | 7 | 0.14 Mbit/s |
| 16 | 15 | 0.31 Mbit/s |
| 32 | 31 | 0.64 Mbit/s |

Scale these figures by your game's own send rate. The number of connections also grows: a mesh of
N players has N × (N − 1) / 2 peer connections, so 28 at 8 players and 120 at 16.

## What the server saves

A room whose players connect directly costs the server only their WebSocket connections and pings.
The game data does not go through the server, so it uses no server bandwidth and no relay CPU.
A model in [#2052](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/2052) gives a
t4g.micro 2.0 to 3.3 times its two-player rooms when 50% to 70% of the player pairs connect
directly. This is a model, not a measurement.

Not every pair can connect directly. Published shares of pairs that connect without a relay:

| Source | Direct share |
| --- | --- |
| [callstats.io](https://webrtchacks.com/usage-stats/), conference calls in 2015 and 2016 | 78% |
| [Tailscale](https://tailscale.com/blog/nat-traversal-improvements-pt-1), 2025 (with its own traversal methods) | "well north of 90%" |
| [libp2p hole punching](https://arxiv.org/abs/2604.12484), 2026, 4.4 million attempts | 70% ± 7% |

Mobile networks are worse: carrier-grade NAT runs in over 92% of cellular networks, and 40% of those
NATs are symmetric ([IMC 2016](https://arxiv.org/abs/1605.05606)).

## The relay floor stays open

The server relay is the floor under every peer-to-peer path. The server relays `GameData` from any
member at any time. When a client's peer-to-peer path fails, the client reports
`TransportStatus { connected: false }` and sends through the relay again. See the
[Transport Fallback Contract](../architecture/transport-fallback.md), which also recommends a
data-channel configuration.

## What a direct path loses

- **Player addresses.** Each player learns the IP addresses of the players it connects to. A
  relay-only ICE policy hides them, but then the pair sends through a TURN server, which costs relay
  bytes again.
- **Server limits.** Direct traffic does not pass the server's per-player rate limits or message
  size caps.
- **Spectators.** A spectator receives game data only through the relay, so the game must also send
  a relay copy. See [Spectator Mode](spectator-mode.md).

The relay does not inspect game data, so a direct path skips no server validation.

## Client support

| Client | Data channel |
| --- | --- |
| Godot SDK | Ships `SFWebRTCMesh`. |
| Rust SDK | Has the `WebRtcDriver` seam, but the game supplies the WebRTC stack. A driver crate is planned in [Rust SDK #333](https://github.com/Ambiguous-Interactive/signal-fish-client-rust/issues/333). |
| C# SDK | Signaling only. A Unity package on `com.unity.webrtc` is planned in [C# SDK #188](https://github.com/Ambiguous-Interactive/signal-fish-client-dotnet/issues/188). |

Advertise `mesh` or `host` only from a client that has a data channel. One member that advertises
only `relay` keeps the whole room on the relay.
