"""Controls for the #1926 CPU bucket classifier."""

import contextlib
import importlib.util
import io
import math
import sys
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "perf_cpu_buckets", Path(__file__).with_name("perf_cpu_buckets.py")
)
assert spec is not None
assert spec.loader is not None
buckets = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = buckets
spec.loader.exec_module(buckets)

BINARY = "/srv/signal-fish-server"
LIBC = "/usr/lib/aarch64-linux-gnu/libc.so.6"
SERVER_TASK = (
    "signal_fish_server::websocket::connection::handle_socket_supervised::{{closure}}"
)
HARNESS = "tokio::runtime::task::harness::Harness<T,S>::poll"


def sample(*frames: tuple[str, str]) -> str:
    """One `perf script` sample, leaf first, as perf prints it."""
    lines = ["tokio-rt-worker 4242 100.000001:          1 cycles:u: "]
    for index, (symbol, dso) in enumerate(frames):
        lines.append(f"\t{0x1000 + index:16x} {symbol}+0x10 ({dso})")
    return "\n".join(lines) + "\n\n"


# (name, frames leaf first, expected class). One row per rule.
CASES = [
    (
        "copy inside tungstenite counts as tungstenite",
        [
            ("__memcpy_generic", LIBC),
            ("tungstenite::protocol::frame::Frame::format", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "tungstenite",
    ),
    (
        "allocation under server code is a primitive",
        [
            ("_int_malloc", LIBC),
            ("malloc", LIBC),
            ("alloc::raw_vec::finish_grow", BINARY),
            (SERVER_TASK, BINARY),
            (HARNESS, BINARY),
        ],
        "alloc_memcpy",
    ),
    (
        "outline atomic under server code",
        [
            ("__aarch64_cas8_acq_rel", BINARY),
            ("alloc::sync::Arc<T>::drop_slow", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "locks_atomics",
    ),
    (
        "clock read inside the tokio timer counts as timer",
        [
            ("__kernel_clock_gettime", "[vdso]"),
            ("__GI___clock_gettime", LIBC),
            ("std::sys::pal::unix::time::Timespec::now", BINARY),
            ("tokio::runtime::time::Driver::park_internal", BINARY),
        ],
        "tokio_timer",
    ),
    (
        "clock read under server code",
        [
            ("__kernel_clock_gettime", "[vdso]"),
            ("std::sys::pal::unix::time::Instant::now", BINARY),
            (
                "signal_fish_server::server::game_data::while_relay_open::{{closure}}",
                BINARY,
            ),
            (HARNESS, BINARY),
        ],
        "clock",
    ),
    (
        "serde_json parser",
        [("serde_json::de::Deserializer<R>::parse_any", BINARY), (SERVER_TASK, BINARY)],
        "json_decode",
    ),
    (
        "derived visitor in the server crate is decode",
        [
            (
                "<signal_fish_server::protocol::_::<impl serde::de::Deserialize for "
                "signal_fish_server::protocol::ClientMessage>::deserialize::__Visitor "
                "as serde::de::Visitor>::visit_map",
                BINARY,
            ),
            (SERVER_TASK, BINARY),
        ],
        "json_decode",
    ),
    (
        "serde_json writer",
        [("serde_json::ser::format_escaped_str", BINARY), (SERVER_TASK, BINARY)],
        "json_encode",
    ),
    (
        "Value tree drop",
        [
            ("free", LIBC),
            ("core::ptr::drop_in_place<serde_json::value::Value>", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "json_value",
    ),
    (
        "payload size walk",
        [
            ("signal_fish_server::server::game_data::game_data_json_len", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "json_value",
    ),
    (
        "scheduler loop",
        [("tokio::runtime::scheduler::multi_thread::worker::Context::run", BINARY)],
        "tokio_scheduler",
    ),
    (
        "socket write stub through mio",
        [
            ("__GI___libc_write", LIBC),
            ("mio::io_source::IoSource<T>::do_io", BINARY),
            ("tokio::net::tcp::stream::TcpStream::poll_write_priv", BINARY),
        ],
        "socket_io",
    ),
    (
        "futex syscall stub counts as its lock",
        [
            ("syscall", LIBC),
            ("std::sys::pal::unix::futex::futex_wait", BINARY),
            ("std::sys::sync::mutex::futex::Mutex::lock_contended", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "locks_atomics",
    ),
    (
        "bare syscall stub under server code",
        [("__GI___libc_write", LIBC), (SERVER_TASK, BINARY)],
        "syscall",
    ),
    (
        "server code with no primitive",
        [(SERVER_TASK, BINARY), (HARNESS, BINARY)],
        "other",
    ),
    (
        "log formatting",
        [
            ("tracing_subscriber::fmt::format::Format<F,T>::format_event", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "tracing",
    ),
    # Stacks copied from a real `perf script --no-inline` capture (#1926, C4).
    (
        "real socket send through tungstenite",
        [
            ("__send@GLIBC_2.17", LIBC),
            ("tokio::net::tcp::stream::TcpStream::poll_write_priv", BINARY),
            (
                "<hyper_util::common::rewind::Rewind<T> as hyper::rt::io::Write>::poll_write",
                BINARY,
            ),
            ("tungstenite::protocol::frame::FrameCodec::write_out_buffer", BINARY),
            (
                "signal_fish_server::websocket::sending::send_materialized_frame::{{closure}}",
                BINARY,
            ),
        ],
        "socket_io",
    ),
    (
        "real send stub directly under server code",
        [("__send@GLIBC_2.17", LIBC), (SERVER_TASK, BINARY)],
        "syscall",
    ),
    (
        "copy inside the server writer that serde_json encodes into",
        [
            ("__memcpy_generic", LIBC),
            (
                "<signal_fish_server::websocket::sending::FallibleVecWriter as std::io::Write>::write_all",
                BINARY,
            ),
            ("serde_json::ser::format_escaped_str", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "json_encode",
    ),
    (
        "glibc internal realloc name",
        [("__GI___libc_realloc", LIBC), (SERVER_TASK, BINARY)],
        "alloc_memcpy",
    ),
    (
        "glibc low-level lock",
        [("__lll_lock_wait_private", LIBC), (SERVER_TASK, BINARY)],
        "locks_atomics",
    ),
    (
        "outbound size estimate walks the Value tree",
        [
            (
                "signal_fish_server::websocket::sending::estimated_json_value_len_bounded",
                BINARY,
            ),
            (SERVER_TASK, BINARY),
        ],
        "json_value",
    ),
    (
        "tokio I/O driver readiness",
        [
            ("tokio::runtime::io::registration::Registration::poll_ready", BINARY),
            (SERVER_TASK, BINARY),
        ],
        "tokio_scheduler",
    ),
    ("unresolved leaf", [("[unknown]", LIBC)], "other"),
    ("sample with no frames", [], "other"),
]


class ClassifyTests(unittest.TestCase):
    def test_each_rule_puts_its_stack_in_the_expected_class(self):
        for name, frames, expected in CASES:
            with self.subTest(name):
                parsed = list(buckets.parse_samples(io.StringIO(sample(*frames))))
                self.assertEqual(len(parsed), 1)
                self.assertEqual(buckets.classify(parsed[0]), expected)

    def test_every_class_maps_to_a_reported_bucket(self):
        self.assertTrue(set(buckets.CLASS_TO_BUCKET.values()) <= set(buckets.BUCKETS))
        classes = {expected for _, _, expected in CASES}
        self.assertEqual(classes, set(buckets.CLASS_TO_BUCKET))


class ParseTests(unittest.TestCase):
    def test_inlined_frames_match_patterns_but_do_not_decide_the_bucket(self):
        text = (
            "tokio-rt-worker 1 1.0:          1 cycles:u: \n"
            "\t           a10f4 finish<core::hash::sip::Sip13Rounds>+0x94 (inlined)\n"
            "\t           a10f4 hash_u64<uuid::Uuid, signal_fish_server::Session>+0x94 (inlined)\n"
            "\t          9e1adb tokio::runtime::io::driver::Driver::turn+0x263 (/srv/signal-fish-server)\n"
            "\n"
        )
        [frames] = list(buckets.parse_samples(io.StringIO(text)))
        self.assertEqual([frame.inlined for frame in frames], [True, True, False])
        self.assertEqual(buckets.classify(frames), "tokio_scheduler")
        result = buckets.attribute(io.StringIO(text), ["Sip13Rounds"])
        self.assertEqual(result.patterns, {"Sip13Rounds": 1})

    def test_samples_split_on_headers_without_blank_lines(self):
        text = sample(("malloc", LIBC)).rstrip("\n") + "\n" + sample(("free", LIBC))
        self.assertEqual(len(list(buckets.parse_samples(io.StringIO(text)))), 2)

    def test_header_padded_with_leading_spaces_keeps_its_frames(self):
        text = sample(("malloc", LIBC), (SERVER_TASK, BINARY)).replace(
            "tokio-rt-worker", " short-name", 1
        )
        [frames] = list(buckets.parse_samples(io.StringIO(text)))
        self.assertEqual([frame.symbol for frame in frames], ["malloc", SERVER_TASK])

    def test_header_without_call_chain_gives_its_leaf_frame(self):
        text = (
            " tokio-rt-worker 4242 100.000001:          1 cycles:u:      9e1adb "
            "serde_json::de::Deserializer<R>::parse_any+0x10 (/srv/signal-fish-server)\n"
            "signal-fish-ser 4241 100.000002:          1 cycles:u:      ec0f4 malloc+0x4 (/usr/lib/libc.so.6)\n"
        )
        parsed = list(buckets.parse_samples(io.StringIO(text)))
        self.assertEqual(
            [buckets.classify(frames) for frames in parsed],
            ["json_decode", "alloc_memcpy"],
        )


class ShareTests(unittest.TestCase):
    def test_kernel_is_the_stime_share_and_user_buckets_scale_by_utime(self):
        text = sample(("tungstenite::protocol::frame::Frame::format", BINARY)) + sample(
            ("serde_json::ser::format_escaped_str", BINARY)
        )
        result = buckets.attribute(io.StringIO(text), ["tungstenite"])
        shares = buckets.bucket_shares(result, utime=25, stime=75)
        self.assertAlmostEqual(shares["kernel network and syscalls (stime)"], 0.75)
        self.assertAlmostEqual(shares["tungstenite framing and copies"], 0.125)
        self.assertAlmostEqual(shares["serde_json encode"], 0.125)
        self.assertTrue(math.isclose(sum(shares.values()), 1.0))
        self.assertEqual(result.patterns, {"tungstenite": 1})

    def test_without_ticks_shares_are_of_user_samples(self):
        result = buckets.attribute(io.StringIO(sample(("malloc", LIBC))))
        shares = buckets.bucket_shares(result, utime=0, stime=0)
        self.assertEqual(shares["allocation and memcpy"], 1.0)
        self.assertEqual(shares["kernel network and syscalls (stime)"], 0.0)
        out = io.StringIO()
        buckets.render(result, 0, 0, False, out)
        self.assertIn("| Bucket | Share of user samples |", out.getvalue())
        self.assertNotIn("server CPU", out.getvalue())

    def test_user_side_socket_samples_stay_out_of_the_kernel_row(self):
        text = sample(("mio::io_source::IoSource<T>::do_io", BINARY))
        shares = buckets.bucket_shares(
            buckets.attribute(io.StringIO(text)), utime=25, stime=75
        )
        self.assertAlmostEqual(shares["kernel network and syscalls (stime)"], 0.75)
        self.assertAlmostEqual(
            shares["socket I/O and syscall stubs (user space)"], 0.25
        )

    def test_a_repeated_pattern_counts_each_sample_once(self):
        result = buckets.attribute(
            io.StringIO(sample(("malloc", LIBC))), ["malloc", "malloc"]
        )
        self.assertEqual(result.patterns, {"malloc": 1})

    def test_a_pattern_with_no_match_reports_zero(self):
        result = buckets.attribute(
            io.StringIO(sample(("malloc", LIBC))), ["effective_player_id"]
        )
        self.assertEqual(result.patterns, {"effective_player_id": 0})


class MainTests(unittest.TestCase):
    def test_kernel_frames_are_refused(self):
        for dso in ("[kernel.kallsyms]", "[ext4]"):
            with self.subTest(dso), tempfile.TemporaryDirectory() as directory:
                path = Path(directory) / "perf.txt"
                path.write_text(sample(("tcp_sendmsg", dso), ("__libc_sendto", LIBC)))
                error = io.StringIO()
                with (
                    contextlib.redirect_stderr(error),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    code = buckets.main([str(path), "--utime", "1", "--stime", "1"])
                self.assertEqual(code, 2)
                self.assertIn("--all-user", error.getvalue())

    def test_user_space_bracketed_mappings_are_not_kernel(self):
        for dso in ("[vdso]", "[unknown]", "[heap]", "[anon:tokio]"):
            with self.subTest(dso):
                self.assertFalse(buckets.Frame("__kernel_clock_gettime", dso).kernel)

    def test_inlined_frames_give_a_warning(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "perf.txt"
            path.write_text(sample(("malloc", "inlined"), ("malloc", LIBC)))
            error = io.StringIO()
            with (
                contextlib.redirect_stderr(error),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                code = buckets.main([str(path)])
        self.assertEqual(code, 0)
        self.assertIn("--no-inline", error.getvalue())

    def test_a_bad_pattern_is_a_usage_error(self):
        with (
            contextlib.redirect_stderr(io.StringIO()),
            self.assertRaises(SystemExit) as raised,
        ):
            buckets.main(["-", "--stack-contains", "("])
        self.assertEqual(raised.exception.code, 2)

    def test_user_samples_print_the_table(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "perf.txt"
            path.write_text(sample(("malloc", LIBC)))
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                code = buckets.main([str(path), "--utime", "1", "--stime", "3"])
        self.assertEqual(code, 0)
        self.assertIn("| allocation and memcpy | 25.0% |", out.getvalue())


if __name__ == "__main__":
    unittest.main()
