#!/usr/bin/env python3
"""Put `perf script` samples of the server into the CPU buckets of #1926.

Each sample's stack is read from the leaf toward the root. The first frame of
a component (serde_json, tungstenite, tokio, socket I/O, tracing) owns the
sample, so a `memcpy` inside tungstenite counts as tungstenite. When the walk
reaches server code or the root first, the innermost primitive below that
point decides: a clock read, a lock or atomic, an allocation or copy, or a
syscall stub. Server code with no primitive below it counts as `other`.
Classify `perf script --no-inline` output. With inline expansion, `perf`
prints inlined frames without a module path, and some addresses get only
inlined lines. The script skips inlined frames for the bucket and warns when
it sees them. `--stack-contains` patterns also match inlined frames.

The model needs user-space samples only (`perf record --all-user`); the
script refuses samples with kernel frames. Pass the server's `utime` and
`stime` ticks over the same interval: the kernel bucket is the `stime` share,
and user buckets are scaled by the `utime` share.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from dataclasses import dataclass, field
from typing import Iterable, Iterator, Sequence, TextIO

# Component owners, tested on each frame in this order.
COMPONENTS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "json_decode",
        re.compile(
            r"serde_json::(de|read|value::de)\b|serde_json::from_"
            r"|serde(_core)?::(de::|__private::de)"
        ),
    ),
    (
        "json_encode",
        re.compile(
            r"serde_json::(ser|value::ser)\b|serde_json::to_"
            r"|serde(_core)?::(ser::|__private::ser)"
        ),
    ),
    (
        "json_value",
        re.compile(
            r"serde_json::(value|map)::|<serde_json::value::Value>"
            r"|game_data_json_len|estimated_json_value_len"
        ),
    ),
    (
        "tungstenite",
        re.compile(r"\btungstenite::|tokio_tungstenite::|axum::extract::ws::"),
    ),
    ("tokio_timer", re.compile(r"tokio::(runtime::)?time::")),
    (
        "tokio_scheduler",
        re.compile(
            r"tokio::runtime::(scheduler|task|park|driver|io|context|coop|blocking)"
        ),
    ),
    ("socket_io", re.compile(r"tokio::(net|io)::|\bmio::")),
    ("tracing", re.compile(r"\btracing(_core|_subscriber)?::")),
)

# A frame of the server crate ends the owner search, except a server
# `std::io::Write` impl: serde_json encodes through `FallibleVecWriter`.
BOUNDARY = re.compile(r"signal_fish_server::")
TRANSPARENT = re.compile(r" as std::io::Write>::")

# Primitives, tested on each frame in this order.
PRIMITIVES: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "clock",
        re.compile(r"clock_gettime|Instant::now|SystemTime::now|time::Timespec::now"),
    ),
    (
        "locks_atomics",
        re.compile(
            r"^__aarch64_(ldadd|ldclr|ldeor|ldset|swp|cas)|futex|^__lll_lock|parking_lot|lock_api::"
            r"|std::sync::|std::sys::sync::|tokio::sync::|dashmap::lock"
        ),
    ),
    (
        "alloc_memcpy",
        re.compile(
            r"^(__)?(libc_)?(malloc|calloc|realloc|free|cfree|memcpy|memmove|memset)\b"
            r"|^_int_(malloc|free|realloc)|^__memcpy|^__memmove|^__memset|^malloc_consolidate"
            r"|^tcache_|^unlink_chunk|__rust_(alloc|dealloc|realloc)|alloc::alloc::"
            r"|^__GI___libc_(malloc|calloc|realloc|free)|^sysmalloc|^posix_memalign|^__rdl_"
        ),
    ),
    (
        "syscall",
        re.compile(
            r"^(__GI_)?(__libc_|__)?(write|writev|read|readv|send|sendmsg|sendto|recv|recvmsg"
            r"|recvfrom|epoll_wait|epoll_pwait|epoll_ctl|syscall|sched_yield|close|accept4)\b"
            r"|^__GI___(libc_)?(write|writev|read|send|sendmsg|recv|recvfrom|epoll_wait|close)"
        ),
    ),
)

# Report rows: issue #1926 buckets plus three named parts of `other`.
BUCKETS: tuple[str, ...] = (
    "kernel network and syscalls (stime)",
    "socket I/O and syscall stubs (user space)",
    "tungstenite framing and copies",
    "serde_json decode",
    "serde_json encode",
    "serde_json Value tree",
    "tokio scheduler",
    "tokio timer",
    "locks and atomics",
    "allocation and memcpy",
    "clock reads outside tokio",
    "tracing",
    "other",
)

CLASS_TO_BUCKET: dict[str, str] = {
    "socket_io": "socket I/O and syscall stubs (user space)",
    "syscall": "socket I/O and syscall stubs (user space)",
    "tungstenite": "tungstenite framing and copies",
    "json_decode": "serde_json decode",
    "json_encode": "serde_json encode",
    "json_value": "serde_json Value tree",
    "tokio_scheduler": "tokio scheduler",
    "tokio_timer": "tokio timer",
    "locks_atomics": "locks and atomics",
    "alloc_memcpy": "allocation and memcpy",
    "clock": "clock reads outside tokio",
    "tracing": "tracing",
    "other": "other",
}

FRAME = re.compile(
    r"^\s+[0-9a-f]+\s+(?P<symbol>.*?)(?:\+0x[0-9a-f]+)?\s+\((?P<dso>[^)]*)\)\s*$"
)
# A sample header: `comm tid[/pid] [cpu] seconds.micros:`. `perf script`
# pads short command names with leading spaces.
HEADER = re.compile(r"^\s*\S.*?\s\d+(?:/\d+)?\s+(?:\[\d+\]\s+)?\d+\.\d+:")
# Without call chains, the header line ends with the sampled address after the
# period and the event name (`1 cycles:u:`).
HEADER_LEAF = re.compile(
    r"\s\d+\s+[A-Za-z][\w.:-]*:\s+[0-9a-f]+\s+(?P<symbol>\S.*?)(?:\+0x[0-9a-f]+)?"
    r"\s+\((?P<dso>[^)]*)\)\s*$"
)

# Bracketed DSOs that are user-space mappings. Any other bracketed DSO, such
# as `[kernel.kallsyms]` or a module like `[ext4]`, is kernel code.
USER_SPACE_DSO = re.compile(
    r"^\[(vdso|vsyscall|vectors|sigpage|uprobes|heap|stack|unknown|anon.*|jit.*)\]$"
)


@dataclass(frozen=True)
class Frame:
    symbol: str
    dso: str

    @property
    def inlined(self) -> bool:
        return self.dso == "inlined"

    @property
    def kernel(self) -> bool:
        return self.dso.startswith("[") and not USER_SPACE_DSO.match(self.dso)


@dataclass
class Attribution:
    samples: int = 0
    kernel_samples: int = 0
    inlined_samples: int = 0
    classes: dict[str, int] = field(default_factory=dict)
    patterns: dict[str, int] = field(default_factory=dict)


def parse_samples(lines: Iterable[str]) -> Iterator[list[Frame]]:
    """Yield each sample's frames, leaf first, from `perf script` text."""
    frames: list[Frame] | None = None
    for raw in lines:
        line = raw.rstrip("\n")
        if not line.strip():
            if frames is not None:
                yield frames
            frames = None
        elif HEADER.match(line):
            if frames is not None:
                yield frames
            leaf = HEADER_LEAF.search(line)
            frames = [Frame(leaf["symbol"], leaf["dso"])] if leaf else []
        elif frames is not None:
            match = FRAME.match(line)
            if match:
                frames.append(Frame(match["symbol"], match["dso"]))
    if frames is not None:
        yield frames


def _first(patterns: Sequence[tuple[str, re.Pattern[str]]], symbol: str) -> str | None:
    for name, pattern in patterns:
        if pattern.search(symbol):
            return name
    return None


def classify(frames: Sequence[Frame]) -> str:
    """Return the class of one sample (a key of CLASS_TO_BUCKET)."""
    primitive: str | None = None
    # perf prints inlined frames without a module path: skip them, so inlined
    # code counts toward the function that holds it.
    for frame in (frame for frame in frames if not frame.inlined):
        component = _first(COMPONENTS, frame.symbol)
        if component is not None:
            return component
        if BOUNDARY.search(frame.symbol) and not TRANSPARENT.search(frame.symbol):
            break
        found = _first(PRIMITIVES, frame.symbol)
        # A syscall stub is explained by the lock or clock that made it.
        if found is not None and (primitive is None or primitive == "syscall"):
            primitive = found
    return primitive or "other"


def attribute(lines: Iterable[str], patterns: Sequence[str] = ()) -> Attribution:
    result = Attribution()
    compiled = [(text, re.compile(text)) for text in dict.fromkeys(patterns)]
    result.patterns = dict.fromkeys(dict.fromkeys(patterns), 0)
    for frames in parse_samples(lines):
        result.samples += 1
        if any(frame.kernel for frame in frames):
            result.kernel_samples += 1
        if any(frame.inlined for frame in frames):
            result.inlined_samples += 1
        name = classify(frames)
        result.classes[name] = result.classes.get(name, 0) + 1
        for text, pattern in compiled:
            if any(pattern.search(frame.symbol) for frame in frames):
                result.patterns[text] += 1
    return result


def bucket_shares(result: Attribution, utime: int, stime: int) -> dict[str, float]:
    """Share of server CPU per bucket. With no ticks, shares of user samples."""
    total_ticks = utime + stime
    user_part = utime / total_ticks if total_ticks else 1.0
    shares = dict.fromkeys(BUCKETS, 0.0)
    if total_ticks:
        shares["kernel network and syscalls (stime)"] = stime / total_ticks
    for name, count in result.classes.items():
        if result.samples:
            shares[CLASS_TO_BUCKET[name]] += user_part * count / result.samples
    return shares


def render(
    result: Attribution, utime: int, stime: int, as_json: bool, out: TextIO
) -> None:
    shares = bucket_shares(result, utime, stime)
    pattern_shares = {
        text: (utime / (utime + stime) if utime + stime else 1.0)
        * count
        / result.samples
        for text, count in result.patterns.items()
        if result.samples
    }
    if as_json:
        json.dump(
            {
                "samples": result.samples,
                "utime_ticks": utime,
                "stime_ticks": stime,
                "classes": result.classes,
                "buckets": shares,
                "patterns": pattern_shares,
            },
            out,
            indent=2,
            sort_keys=True,
        )
        out.write("\n")
        return
    unit = "server CPU" if utime + stime else "user samples"
    out.write(f"samples {result.samples}, utime {utime}, stime {stime} ticks\n\n")
    out.write(f"| Bucket | Share of {unit} |\n| --- | ---: |\n")
    for bucket in BUCKETS:
        out.write(f"| {bucket} | {100 * shares[bucket]:.1f}% |\n")
    for text, share in pattern_shares.items():
        out.write(f"stack contains {text!r}: {100 * share:.1f}% of {unit}\n")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("script", help="`perf script` output file, or - for stdin")
    parser.add_argument("--utime", type=int, default=0, help="server utime ticks")
    parser.add_argument("--stime", type=int, default=0, help="server stime ticks")
    parser.add_argument(
        "--stack-contains",
        action="append",
        default=[],
        metavar="REGEX",
        help="also report the CPU share of samples with a matching frame",
    )
    parser.add_argument("--json", action="store_true", help="write JSON")
    args = parser.parse_args(argv)
    if args.utime < 0 or args.stime < 0:
        parser.error("ticks must not be negative")
    for text in args.stack_contains:
        try:
            re.compile(text)
        except re.error as error:
            parser.error(f"bad --stack-contains pattern {text!r}: {error}")
    if args.script == "-":
        result = attribute(sys.stdin, args.stack_contains)
    else:
        with open(args.script, encoding="utf-8", errors="replace") as handle:
            result = attribute(handle, args.stack_contains)
    if result.samples == 0:
        print("no samples", file=sys.stderr)
        return 1
    if result.kernel_samples:
        print(
            f"{result.kernel_samples} samples have kernel frames; "
            "record with `perf record --all-user`",
            file=sys.stderr,
        )
        return 2
    if result.inlined_samples:
        print(
            f"warning: {result.inlined_samples} samples have inlined frames; "
            "use `perf script --no-inline` for the buckets",
            file=sys.stderr,
        )
    render(result, args.utime, args.stime, args.json, sys.stdout)
    return 0


if __name__ == "__main__":
    sys.exit(main())
