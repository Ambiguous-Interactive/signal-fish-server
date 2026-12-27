#!/usr/bin/env python3
"""Verify one Godot native/Web assessment against the negotiated profile contract."""

import argparse
import json
import sys
from pathlib import Path
from typing import Any

LABELS = {
    "reliable": (1, True),
    "ordered": (2, True),
    "unreliable": (3, False),
}


def _native_snapshots(path: Path) -> list[dict[str, Any]]:
    snapshots = []
    for line in path.read_text().splitlines():
        try:
            value = json.loads(line)
        except json.JSONDecodeError:
            continue
        for candidate in (value.get("snapshot"), value.get("result")):
            if not isinstance(candidate, dict):
                continue
            properties = candidate.get("channel_properties")
            if isinstance(properties, dict) and properties:
                snapshots.append(candidate)
    return snapshots


def _fail(errors: list[str], message: str) -> None:
    errors.append(message)


def _phase_numbers(phases: object, name: str, errors: list[str]) -> None:
    if not isinstance(phases, list) or len(phases) != 2:
        _fail(errors, f"{name} must have two phases, got {phases!r}")
        return
    numbers = [phase.get("phase") for phase in phases]
    if numbers != [1, 2]:
        _fail(errors, f"{name} phases must be 1 and 2, got {numbers!r}")


def _expected_godot_limits(stable: bool, web: bool) -> tuple[object, object]:
    if not stable:
        return 1, None
    sentinel = 0 if web else -1
    return sentinel, sentinel


def _verify_godot_phase(
    phase: dict[str, Any],
    *,
    stable: bool,
    lifetime: object,
    retransmits: object,
    errors: list[str],
) -> None:
    number = phase.get("phase")
    channels = phase.get("channels") or []
    labels = [channel.get("label") for channel in channels if isinstance(channel, dict)]
    if len(labels) != len(set(labels)):
        _fail(errors, f"godot phase {number} has duplicate labels: {labels}")
    actual = {
        channel.get("label"): channel
        for channel in channels
        if isinstance(channel, dict)
    }
    for label, (identifier, ordered) in LABELS.items():
        channel = actual.get(label)
        if channel is None:
            _fail(errors, f"godot phase {number} missing {label}")
            continue
        if channel.get("id") != identifier:
            _fail(errors, f"godot phase {number} {label} id={channel.get('id')}")
        if channel.get("ordered") is not ordered:
            _fail(
                errors, f"godot phase {number} {label} ordered={channel.get('ordered')}"
            )
        expected_lifetime = None if (not stable and label == "reliable") else lifetime
        if channel.get("lifetime") != expected_lifetime:
            _fail(
                errors,
                f"godot phase {number} {label} lifetime={channel.get('lifetime')}",
            )
        expected_retransmits = None if not stable else retransmits
        if channel.get("retransmits") != expected_retransmits:
            _fail(
                errors,
                f"godot phase {number} {label} retransmits={channel.get('retransmits')}",
            )


def _verify_native_snapshot(
    snapshot: dict[str, Any],
    *,
    stable: bool,
    errors: list[str],
    verified: set[str],
    observed_streams: dict[str, object],
) -> bool:
    properties = snapshot["channel_properties"]
    if not any(
        isinstance(entry, dict) and "max_packet_life_time" in entry
        for entry in properties.values()
    ):
        return False
    channels = {
        channel.get("label"): channel.get("stream_id")
        for channel in snapshot.get("transport_channels") or []
        if isinstance(channel, dict)
    }
    for required in ("ordered", "unreliable"):
        entry = properties.get(required)
        if not isinstance(entry, dict) or "max_packet_life_time" not in entry:
            _fail(errors, f"native snapshot missing {required} settings")
    for label, (identifier, ordered) in LABELS.items():
        stream = channels.get(label)
        if stream is not None:
            observed_streams[label] = stream
        if stream != identifier:
            _fail(errors, f"native {label} stream={stream} expected {identifier}")
        entry = properties.get(label)
        if not isinstance(entry, dict) or "max_packet_life_time" not in entry:
            continue
        verified.add(label)
        if entry.get("negotiated") is not True:
            _fail(errors, f"native {label} is not negotiated")
        if entry.get("ordered") is not ordered:
            _fail(errors, f"native {label} ordered={entry.get('ordered')}")
        expected_lifetime = 1 if (not stable and label != "reliable") else None
        if entry.get("max_packet_life_time") != expected_lifetime:
            _fail(
                errors,
                f"native {label} lifetime={entry.get('max_packet_life_time')}",
            )
        if "max_retransmits" not in entry:
            _fail(errors, f"native {label} missing max_retransmits")
        elif entry.get("max_retransmits") is not None:
            _fail(
                errors,
                f"native {label} retransmits={entry.get('max_retransmits')}",
            )
    return True


def verify(assessment_path: Path, native_jsonl: Path, *, stable: bool) -> list[str]:
    assessment = json.loads(assessment_path.read_text())
    errors: list[str] = []
    web = assessment.get("runtime") == "web"
    lifetime, retransmits = _expected_godot_limits(stable, web)

    reference = assessment.get("reference")
    if not isinstance(reference, dict):
        return ["assessment has no reference object"]
    if reference.get("done") is not True:
        _fail(errors, "reference did not finish")
    if reference.get("error"):
        _fail(errors, f"reference error: {reference['error']}")

    phases = reference.get("phases")
    _phase_numbers(phases, "reference", errors)
    if isinstance(phases, list):
        for phase in phases:
            number = phase.get("phase")
            if phase.get("sent") is not True:
                _fail(errors, f"reference phase {number} did not send")
            received = set(phase.get("received") or [])
            if not {"reliable", "unreliable"}.issubset(received):
                _fail(errors, f"reference phase {number} missing labels: {received}")
            for field in (
                "snapshot_sent",
                "snapshot_received",
                "snapshot_acknowledged",
            ):
                if phase.get(field) != 128:
                    _fail(
                        errors, f"reference phase {number} {field}={phase.get(field)}"
                    )
            retirement = phase.get("retirement") or {}
            closed = set(retirement.get("closed_labels") or [])
            if not set(LABELS).issubset(closed):
                _fail(
                    errors,
                    f"reference phase {number} did not retire all labels: {closed}",
                )
            if phase.get("remote_closed") is not True:
                _fail(errors, f"reference phase {number} remote link stayed open")

    godot_phases = assessment.get("godot_phases")
    _phase_numbers(godot_phases, "godot", errors)
    if isinstance(godot_phases, list):
        for phase in godot_phases:
            _verify_godot_phase(
                phase,
                stable=stable,
                lifetime=lifetime,
                retransmits=retransmits,
                errors=errors,
            )

    evidence = assessment.get("godot_evidence") or {}
    if evidence.get("passed") is not True:
        _fail(errors, "godot evidence did not pass")
    if "Godot Engine" not in str(assessment.get("engine_banner", "")):
        _fail(errors, "assessment has no Godot engine banner")

    snapshots = _native_snapshots(native_jsonl)
    if not snapshots:
        _fail(errors, "native JSONL has no channel snapshot")
    else:
        verified: set[str] = set()
        observed_streams: dict[str, object] = {}
        usable = 0
        for snapshot in snapshots:
            if _verify_native_snapshot(
                snapshot,
                stable=stable,
                errors=errors,
                verified=verified,
                observed_streams=observed_streams,
            ):
                usable += 1
        if usable == 0:
            _fail(errors, "native JSONL has no usable channel snapshot")
        for label, (identifier, _ordered) in LABELS.items():
            if observed_streams.get(label) != identifier:
                _fail(
                    errors,
                    f"native {label} missing stream {identifier}: {observed_streams.get(label)}",
                )
        # A reference-offer teardown can snapshot after reliable has closed.
        # The reliable channel is still covered by the exact snapshot receipts
        # and the current-source contract control.
        for label in ("ordered", "unreliable"):
            if label not in verified:
                _fail(errors, f"native snapshot missing {label} settings")

    return errors


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--assessment", type=Path, required=True)
    parser.add_argument("--native-jsonl", type=Path, required=True)
    parser.add_argument("--profile", choices=("stable", "intended"), default="stable")
    options = parser.parse_args()
    errors = verify(
        options.assessment,
        options.native_jsonl,
        stable=options.profile == "stable",
    )
    if errors:
        for error in errors:
            print(f"FAIL: {error}", file=sys.stderr)
        raise SystemExit(1)
    print(f"PASS: {options.assessment}")


if __name__ == "__main__":
    main()
