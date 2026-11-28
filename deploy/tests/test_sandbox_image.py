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

    def test_rust_toolchain_is_baked_with_checksum_pins(self):
        dockerfile = (IMAGE / "Dockerfile").read_text()
        for arg in (
            "RUST_VERSION",
            "RUSTUP_SHA256_AMD64",
            "RUSTUP_SHA256_ARM64",
            "NEXTEST_SHA256_AMD64",
            "NEXTEST_SHA256_ARM64",
        ):
            match = re.search(rf"^ARG {arg}=(\S+)$", dockerfile, re.M)
            self.assertIsNotNone(match, arg)
            if "SHA256" in arg:
                self.assertRegex(match.group(1), r"^[0-9a-f]{64}$")
        self.assertEqual(dockerfile.count("sha256sum -c"), 5)
        self.assertIn("RUSTUP_HOME=/opt/rust/rustup CARGO_HOME=/opt/rust/cargo", dockerfile)
        self.assertIn("--profile minimal", dockerfile)
        self.assertIn("/opt/rust/toolchain", dockerfile)

    def test_baked_rust_version_matches_the_workspace_rust_version(self):
        manifest = (IMAGE.parents[2] / "Cargo.toml").read_text()
        wanted = re.search(r'^rust-version = "([^"]+)"', manifest, re.M).group(1)
        dockerfile = (IMAGE / "Dockerfile").read_text()
        baked = re.search(r"^ARG RUST_VERSION=(\S+)$", dockerfile, re.M).group(1)
        self.assertEqual(baked, f"{wanted}.0")

    def test_mise_is_baked_with_checksum_pins_and_the_cache_uid_is_written(self):
        dockerfile = (IMAGE / "Dockerfile").read_text()
        for arg in ("MISE_VERSION", "MISE_SHA256_AMD64", "MISE_SHA256_ARM64"):
            self.assertRegex(dockerfile, re.compile(rf"^ARG {arg}=\S+$", re.M))
        self.assertIn("/usr/local/libexec/fleet/mise", dockerfile)
        self.assertIn("sha256sum -c", dockerfile)
        self.assertIn("tool_cache_uid = %s", dockerfile)
        self.assertIn('"$(id -u fleet-job)"', dockerfile)
        self.assertNotIn("[mise]", dockerfile)
        agent = IMAGE.parents[2] / "crates/fleetd/src/agent_exec.rs"
        self.assertIn(
            'MISE_BINARY: &str = "/usr/local/libexec/fleet/mise"', agent.read_text()
        )

    def test_baked_toolchain_path_matches_fleetd(self):
        tools = (IMAGE.parents[2] / "crates/fleetd/src/tools.rs").read_text()
        self.assertIn('BAKED_RUST_DIR: &str = "/opt/rust/toolchain"', tools)

    def test_box_egress_lists_the_crates_hosts(self):
        config = (IMAGE.parents[1] / "box" / "config.toml").read_text()
        for host in ("index.crates.io", "static.crates.io", "crates.io"):
            self.assertIn(f'"{host}"', config)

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
