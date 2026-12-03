# Client-language gameplay encoding study

This study closes the measurements requested in [#771](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/771). TypeScript, C#, and GDScript use the same four
frozen inputs as the [Rust matrix](README.md). No server or client runtime links these harnesses.

## Run

Install Node.js 24, .NET SDK 10.0.402, Godot 4.7.2, and the repository's Rust toolchain. Restore the locked TypeScript graph once:

```bash
npm ci --ignore-scripts --prefix benches/encoding/typescript
python3 benches/encoding/cross_language.py --check
python3 benches/encoding/cross_language.py --seed 1524 --output /tmp/encoding-results
python3 benches/encoding/cross_language.py --verify-recorded /tmp/encoding-results
```

Use `--dotnet /path/to/dotnet` and `--godot /path/to/godot` when needed. The runner builds C# in Release mode. Godot runs headless with stdout silenced. The existing library still
formats its diagnostic strings. That cost remains inside its decode measurement. TypeScript runs through `tsx` with Node.js V8.

The hosted workflow runs the complete correctness controls. Timings are recorded observations, not thresholds. Each benchmark keeps its result observable with a checksum. It warms
each operation for one second, calibrates a fixed iteration count for about 100 ms, then records ten samples at that count. TypeScript and GDScript alternate codec order for every
sample. The uint32 seed (default 1524) and fixture index select the first order; each codec runs first five times and second five times. Each codec measures encode then decode
within its turn. Warmup order, measured warmup duration and count, executed sample orders, and per-operation positions accompany every raw sample. C# has one protobuf codec, so it
records a single-codec order with no seed; its encode and decode series remain separate. This baseline cannot establish a within-runtime codec ranking. Parsing source JSON,
preparing the typed model, verifying results, and writing output happen outside timing. Encode allocates bytes. Decode allocates the codec's owned model. Protobuf-to-corpus
projection happens outside timing. Garbage collection and codec validation remain inside timing. These are client microbenchmarks, not server throughput or network latency
measurements.

## Contracts and controls

The recorded source manifest pins every harness input. Lockfiles and `cross_language.py` are provenance only: a dependency update or a verifier fix records a new hash
without failing historical replay. Dependency manifests (`Cargo.toml`, the C# project, and the TypeScript package file) keep every build, package-metadata, and execution
setting exact; only declared dependency versions are provenance. Each cohort stores the normalized settings in `harness-settings.json`. Replay compares saved samples with
the saved `rust-wire.json`. Cohorts recorded before `harness-settings.json` existed keep exact manifest hashes. The live `--check` run builds the Rust wire oracle with the
current lockfile and checks wire agreement.

The runner checks source lengths and hashes against the corpus manifest. Each language checks logical values and coordinate/velocity float64 bits, including negative zero. The
independent Python oracle checks all twenty cells and their samples. Recorded-source hashes and CSV summaries must agree with the raw samples. Its six value controls reject changed
values, negative-zero loss, missing cells, duplicate cells, changed boolean types, and changed protobuf bytes. Nine order controls also reject missing order evidence, fixed order,
wrong or inconsistent seeds, wrong warmup order, wrong positions, incomplete warmup counts or duration, and missing samples. The saved-record check enforces the requested seed,
the same source hashes, and the recorded build and execution settings. Twenty-three source controls accept dependency versions, lockfiles, and verifier updates. They reject changes
to harness sources, build settings, execution settings, and missing manifest entries. Historical records keep their original format and sources.

The checked-in protobuf schema matches Rust `prost` field tags, integer types, packed repeated doubles, and tile fields. C# and TypeScript protobuf output and GDScript
schema-varint output must equal the Rust export byte for byte for all four shapes. Each language decodes those same bytes in its roundtrip control. Godot's JSON parser produces
double values for integer fields; the harness normalizes known integer fields before timing. Coordinates retain double values.

[StreamPeer](https://docs.godotengine.org/en/4.5/classes/class_streampeer.html) has no `put_uvarint` or `get_uvarint` methods. The local GDScript adapter implements those
operations through `put_u8` and `get_u8`. Its layout matches the Rust schema-varint adapter, including ZigZag axes and little-endian double coordinates. Integer limits, empty
lists, Unicode, and non-float32 coordinate values have separate controls. The GDScript adapter is measurement code, not a general parser.

## Codec limits

| Language | Codec | Contract and limit |
| --- | --- | --- |
| TypeScript | `@msgpack/msgpack` 3.1.3 | Named fields; `forceIntegerToFloat` preserves negative zero but writes every number as float64 |
| TypeScript | `@bufbuild/protobuf` 2.17.0 | Generated schema; packed repeated doubles |
| C# | `Google.Protobuf` 3.36.2 | Generated schema; packed repeated doubles |
| GDScript | Godot4MessagePack | Named fields; integers normalized; floats encoded as float32 |
| GDScript | Schema varint | Schema field order; unsigned LEB128; ZigZag axes; float64 coordinates |

The TypeScript default MessagePack mode turns negative zero into integer zero. A negative control proves that loss. The measured float64 mode preserves all corpus values but pays
for float64 encoding of integer fields too. It is not the Rust named-MessagePack integer layout.

The GDScript library preserves every coordinate in this frozen corpus because these values are exactly representable as float32. Its separate `0.1` control proves that it loses
precision outside that set. A small payload size from that library does not qualify it for the original float64 schema or adoption.

`godot/messagepack.gd` and its license are copies with only whitespace normalized from [Godot4MessagePack](https://github.com/luiherch/Godot4MessagePack), revision
`3804906acd98cd91101215c223ff10c23daf6991`. Its source hash is in the measurement manifest. No upstream fix or production dependency is introduced.

`protoc` 3.21.12 generated C# `Game.cs`. `@bufbuild/protoc-gen-es` 2.12.1 generated TypeScript `game_pb.ts`. Regenerate from the repository root:

```bash
protoc -I benches/encoding/schema --csharp_out=benches/encoding/csharp benches/encoding/schema/game.proto
protoc -I benches/encoding/schema \
  --plugin=protoc-gen-es=benches/encoding/typescript/node_modules/.bin/protoc-gen-es \
  --es_out=benches/encoding/typescript --es_opt=target=ts benches/encoding/schema/game.proto
```

The [ARM baseline](results/2026-10-14-cross-language-aarch64/README.md) records all encode/decode samples, wire bytes, runtime versions, host limits, and source hashes beside the
Rust baseline. Different runtime and model costs limit direct language comparisons. The Rust run uses Criterion's different sampling method. The [adoption decision](ADOPTION.md)
applies the separate gate in #772.

The [November 18 dependency refresh](results/2026-11-18-cross-language-aarch64/README.md) records both starting orders for the current sources, with seeds 1524 and 1525. The [prost
0.14.6 refresh](results/2026-11-16-cross-language-aarch64/README.md) retains both orders for its original sources. The [November 12 order
controls](results/2026-11-12-cross-language-aarch64/README.md) remain historical evidence for their recorded lockfile. The [2026-11-09 dependency
refresh](results/2026-11-09-cross-language-aarch64/README.md) retains its fixed-order observations for the same locks and Godot 4.7.2. The earlier [2026-11-05
refresh](results/2026-11-05-cross-language-aarch64/README.md), [2026-10-28 refresh](results/2026-10-28-cross-language-aarch64/README.md), [2026-10-21
refresh](results/2026-10-21-cross-language-aarch64/README.md), [2026-10-16 refresh](results/2026-10-16-cross-language-aarch64/README.md), and baseline remain historical evidence
for their recorded sources.
