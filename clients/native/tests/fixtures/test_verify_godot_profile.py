import json
import tempfile
import unittest
from pathlib import Path

import verify_godot_profile


def reference_phase(number: int) -> dict[str, object]:
    return {
        "phase": number,
        "sent": True,
        "received": ["reliable", "unreliable"],
        "snapshot_sent": 128,
        "snapshot_received": 128,
        "snapshot_acknowledged": 128,
        "retirement": {
            "closed_labels": ["reliable", "ordered", "unreliable"],
        },
        "remote_closed": True,
    }


def godot_phase(
    number: int,
    lifetime: int,
    retransmits: int | None,
    reliable_limits: tuple[int | None, int | None] | None = None,
) -> dict[str, object]:
    reliable_lifetime, reliable_retransmits = (
        (lifetime, retransmits) if reliable_limits is None else reliable_limits
    )
    return {
        "phase": number,
        "channels": [
            {
                "label": "reliable",
                "id": 1,
                "ordered": True,
                "lifetime": reliable_lifetime,
                "retransmits": reliable_retransmits,
            },
            {
                "label": "ordered",
                "id": 2,
                "ordered": True,
                "lifetime": lifetime,
                "retransmits": retransmits,
            },
            {
                "label": "unreliable",
                "id": 3,
                "ordered": False,
                "lifetime": lifetime,
                "retransmits": retransmits,
            },
        ],
    }


def assessment(
    lifetime: int = -1,
    retransmits: int | None = -1,
    *,
    runtime: str = "native",
    reliable_limits: tuple[int | None, int | None] | None = None,
) -> dict[str, object]:
    return {
        "engine_banner": "Godot Engine v4.7.2.stable",
        "godot_evidence": {"passed": True},
        "runtime": runtime,
        "godot_phases": [
            godot_phase(1, lifetime, retransmits, reliable_limits),
            godot_phase(2, lifetime, retransmits, reliable_limits),
        ],
        "reference": {
            "done": True,
            "error": None,
            "phases": [reference_phase(1), reference_phase(2)],
        },
    }


def native_snapshot(
    lifetime: int | None,
    *,
    retransmits: int | None = None,
    ordered_stream: int = 2,
) -> dict[str, object]:
    return {
        "snapshot": {
            "channel_properties": {
                "reliable": {
                    "negotiated": True,
                    "ordered": True,
                    "max_packet_life_time": None,
                    "max_retransmits": None,
                },
                "ordered": {
                    "negotiated": True,
                    "ordered": True,
                    "max_packet_life_time": lifetime,
                    "max_retransmits": retransmits,
                },
                "unreliable": {
                    "negotiated": True,
                    "ordered": False,
                    "max_packet_life_time": lifetime,
                    "max_retransmits": retransmits,
                },
            },
            "transport_channels": [
                {"label": "reliable", "stream_id": 1},
                {"label": "ordered", "stream_id": ordered_stream},
                {"label": "unreliable", "stream_id": 3},
            ],
        }
    }


class VerifyGodotProfileTests(unittest.TestCase):
    def verify(
        self,
        *,
        data: dict[str, object] | None = None,
        native: dict[str, object] | list[dict[str, object]] | None = None,
        stable: bool = True,
    ) -> list[str]:
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            assessment_path = root / "assessment.json"
            native_path = root / "native.jsonl"
            assessment_path.write_text(json.dumps(data or assessment()))
            rows = (
                native
                if isinstance(native, list)
                else [native or native_snapshot(None)]
            )
            native_path.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
            return verify_godot_profile.verify(
                assessment_path, native_path, stable=stable
            )

    def test_stable_contract_and_gameplay_pass(self) -> None:
        self.assertEqual(self.verify(), [])

    def test_stable_web_zero_is_an_unset_sentinel(self) -> None:
        self.assertEqual(
            self.verify(data=assessment(lifetime=0, retransmits=0, runtime="web")),
            [],
        )

    def test_stable_rejects_godot_finite_lifetime(self) -> None:
        errors = self.verify(data=assessment(lifetime=1))
        self.assertTrue(
            any("godot phase 1 ordered lifetime=1" in error for error in errors),
            errors,
        )

    def test_stable_rejects_native_finite_lifetime(self) -> None:
        errors = self.verify(native=native_snapshot(1))
        self.assertTrue(
            any("native ordered lifetime=1" in error for error in errors),
            errors,
        )

    def test_stable_rejects_godot_retransmit_limit(self) -> None:
        errors = self.verify(data=assessment(retransmits=1))
        self.assertTrue(
            any("godot phase 1 ordered retransmits=1" in error for error in errors),
            errors,
        )

    def test_stable_rejects_native_retransmit_limit(self) -> None:
        errors = self.verify(native=native_snapshot(None, retransmits=1))
        self.assertTrue(
            any("native ordered retransmits=1" in error for error in errors),
            errors,
        )

    def test_intended_profile_accepts_one_millisecond(self) -> None:
        self.assertEqual(
            self.verify(
                data=assessment(
                    lifetime=1,
                    retransmits=None,
                    reliable_limits=(None, None),
                ),
                native=native_snapshot(1),
                stable=False,
            ),
            [],
        )

    def test_intended_profile_rejects_absent_lifetime(self) -> None:
        errors = self.verify(stable=False)
        self.assertTrue(
            any("godot phase 1 ordered lifetime=-1" in error for error in errors),
            errors,
        )

    def test_duplicate_phases_fail(self) -> None:
        data = assessment()
        data["godot_phases"][1] = data["godot_phases"][0]  # type: ignore[index]
        errors = self.verify(data=data)
        self.assertTrue(
            any("godot phases must be 1 and 2" in error for error in errors),
            errors,
        )

    def test_stream_id_mismatch_fails(self) -> None:
        errors = self.verify(native=native_snapshot(None, ordered_stream=42))
        self.assertTrue(
            any("native ordered stream=42 expected 2" in error for error in errors),
            errors,
        )

    def test_missing_stream_id_fails(self) -> None:
        native = native_snapshot(None)
        native["snapshot"]["transport_channels"] = [  # type: ignore[index]
            channel
            for channel in native["snapshot"]["transport_channels"]  # type: ignore[index]
            if channel["label"] != "ordered"
        ]
        errors = self.verify(native=native)
        self.assertTrue(
            any("native ordered missing stream 2" in error for error in errors),
            errors,
        )

    def test_missing_native_retransmit_field_fails(self) -> None:
        native = native_snapshot(None)
        del native["snapshot"]["channel_properties"]["ordered"]["max_retransmits"]  # type: ignore[index]
        errors = self.verify(native=native)
        self.assertTrue(
            any("native ordered missing max_retransmits" in error for error in errors),
            errors,
        )

    def test_missing_settings_in_later_native_snapshot_fail(self) -> None:
        later = native_snapshot(None)
        later["snapshot"]["channel_properties"] = {  # type: ignore[index]
            "reliable": {
                "negotiated": True,
                "ordered": True,
                "max_packet_life_time": None,
                "max_retransmits": None,
            }
        }
        errors = self.verify(native=[native_snapshot(None), later])
        self.assertTrue(
            any(
                "native snapshot missing ordered settings" in error for error in errors
            ),
            errors,
        )

    def test_duplicate_godot_label_fails(self) -> None:
        data = assessment()
        data["godot_phases"][0]["channels"].append(  # type: ignore[index]
            data["godot_phases"][0]["channels"][0]  # type: ignore[index]
        )
        errors = self.verify(data=data)
        self.assertTrue(
            any("duplicate labels" in error for error in errors),
            errors,
        )

    def test_missing_reference_label_fails(self) -> None:
        data = assessment()
        data["reference"]["phases"][0]["received"] = ["reliable"]  # type: ignore[index]
        errors = self.verify(data=data)
        self.assertTrue(any("missing labels" in error for error in errors), errors)


if __name__ == "__main__":
    unittest.main()
