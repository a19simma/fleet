"""Static checks of the sandbox image: unit enablement and the scratch volume format."""

import pathlib
import re
import unittest

IMAGE = pathlib.Path(__file__).resolve().parent.parent / "sandbox" / "image"
UNITS = ("dockerd", "docker-data", "box-enroll", "box-bootlog", "fleetd")


class SandboxImage(unittest.TestCase):
    def test_units_are_enabled_with_systemctl_so_requiredby_takes_effect(self):
        dockerfile = (IMAGE / "Dockerfile").read_text()
        match = re.search(r"systemctl enable ([^&\\]+)", dockerfile)
        self.assertIsNotNone(match)
        self.assertEqual(
            set(match.group(1).split()), {f"{unit}.service" for unit in UNITS}
        )
        self.assertNotIn("multi-user.target.wants", dockerfile)

    def test_scratch_is_formatted_only_when_blank(self):
        script = (IMAGE / "docker-data.sh").read_text()
        self.assertIn("blkid -p", script)
        self.assertNotIn("mkfs.ext4 -q -F", script)
        self.assertIn("e2fsck -p", script)

    def test_requiredby_units_exist(self):
        self.assertIn(
            "RequiredBy=dockerd.service", (IMAGE / "docker-data.service").read_text()
        )
        self.assertIn(
            "RequiredBy=fleetd.service", (IMAGE / "box-enroll.service").read_text()
        )


if __name__ == "__main__":
    unittest.main()
