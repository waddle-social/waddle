#!/usr/bin/env python3
"""Prints the UDID of an available iPhone simulator on the golden iOS runtime.

The app tests render snapshots at a fixed scale, so the iPhone model does
not matter; the runtime does. Screens draw system chrome that differs
between every iOS 27 point release (a run on 27.0, 27.1, 27.2 and 27.3
disagreed on 174, 260, 132 and 132 goldens), so the goldens are recorded on
and compared on exactly GOLDEN_RUNTIME. When the runner image drops it, this
fails instead of quietly comparing against another release; move the pin and
re-record the goldens on the new runtime in the same change.
"""
import json
import subprocess
import sys

devices = json.loads(
    subprocess.run(
        ["xcrun", "simctl", "list", "devices", "available", "--json"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
)["devices"]


GOLDEN_RUNTIME = "com.apple.CoreSimulator.SimRuntime.iOS-27-3"

for device in devices.get(GOLDEN_RUNTIME, []):
    if "iPhone" in device["deviceTypeIdentifier"]:
        print(device["udid"])
        sys.exit(0)

sys.exit(f"No available iPhone simulator on {GOLDEN_RUNTIME}")
