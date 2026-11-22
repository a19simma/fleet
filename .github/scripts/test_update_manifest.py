"""Tests for update_manifest.py: golden manifest and hostile inputs."""

import json
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import update_manifest as um

GOLDEN = HERE / "testdata" / "golden-manifest.json"
BASE = "https://example.invalid/releases/download/v1.2.3"
X86 = "x86_64-unknown-linux-gnu"
ARM = "aarch64-unknown-linux-gnu"
X86_BYTES = b"x86 archive bytes\n"
ARM_BYTES = b"arm archive bytes, a little longer\n"


class Fixture:
    def __enter__(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self.tmp.name)
        return self

    def __exit__(self, *exc):
        self.tmp.cleanup()

    def archive(self, name, data):
        path = self.dir / name
        path.write_bytes(data)
        return path


def build(entries, **over):
    args = dict(version="1.2.3", seq=7, min_protocol=1, base_url=BASE, entries=entries)
    args.update(over)
    return um.build_manifest(**args)


class Golden(unittest.TestCase):
    def test_matches_golden_file(self):
        with Fixture() as fx:
            x86 = fx.archive("fleetd-x86_64-unknown-linux-musl.tar.gz", X86_BYTES)
            arm = fx.archive("fleetd-aarch64-unknown-linux-musl.tar.gz", ARM_BYTES)
            text = build([(ARM, arm), (X86, x86)])
        self.assertEqual(text, GOLDEN.read_text())

    def test_output_parses_in_fleetd_shape(self):
        doc = json.loads(GOLDEN.read_text())
        self.assertEqual(list(doc), ["version", "min_protocol", "seq", "targets"])
        for target in doc["targets"].values():
            self.assertEqual(sorted(target), ["sha256", "size", "url"])
            self.assertRegex(target["sha256"], r"^[0-9a-f]{64}$")

    def test_cli_writes_the_file(self):
        with Fixture() as fx:
            x86 = fx.archive("fleetd-x86_64-unknown-linux-musl.tar.gz", X86_BYTES)
            arm = fx.archive("fleetd-aarch64-unknown-linux-musl.tar.gz", ARM_BYTES)
            out = fx.dir / "manifest.json"
            run = subprocess.run(
                [
                    sys.executable,
                    str(HERE / "update_manifest.py"),
                    "--version", "1.2.3",
                    "--seq", "7",
                    "--base-url", BASE,
                    "--target", f"{X86}={x86}",
                    "--target", f"{ARM}={arm}",
                    "--out", str(out),
                ],
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(run.returncode, 0, run.stderr)
            self.assertEqual(out.read_text(), GOLDEN.read_text())

    def test_cli_refuses_bad_input_with_nonzero_exit(self):
        with Fixture() as fx:
            out = fx.dir / "manifest.json"
            run = subprocess.run(
                [
                    sys.executable,
                    str(HERE / "update_manifest.py"),
                    "--version", "1.2.3",
                    "--seq", "7",
                    "--base-url", BASE,
                    "--target", f"{X86}={fx.dir / 'missing.tar.gz'}",
                    "--out", str(out),
                ],
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertNotEqual(run.returncode, 0)
            self.assertFalse(out.exists())


class Hostile(unittest.TestCase):
    def test_archive_names(self):
        names = [
            "fleetd\nx.tar.gz",
            "fleetd\r\nx.tar.gz",
            'fleetd"x.tar.gz',
            "fleetd'x.tar.gz",
            "fleetd x.tar.gz",
            "fleetd\\x.tar.gz",
            "fleetd@x.tar.gz",
            "fleetd x.tar.gz",
            "fléetd.tar.gz",
            "fleetd#x.tar.gz",
            "fleetd?x.tar.gz",
            "fleetd%2fx.tar.gz",
            ".hidden",
            "a" * 3000 + ".tar.gz",
        ]
        for name in names:
            with self.subTest(name=name):
                with Fixture() as fx:
                    path = fx.dir / name
                    try:
                        path.write_bytes(b"x")
                    except OSError:
                        pass
                    with self.assertRaises(um.ManifestError):
                        build([(X86, path)])

    def test_target_names(self):
        bad = [
            "",
            "X86_64",
            "x86 64",
            "x86\n64",
            "x86/64",
            "x86\\64",
            "x86\"64",
            "t" * 65,
            "é",
            "x86_64 ",
        ]
        for target in bad:
            with self.subTest(target=target):
                with Fixture() as fx:
                    path = fx.archive("fleetd.tar.gz", b"x")
                    with self.assertRaises(um.ManifestError):
                        build([(target, path)])

    def test_missing_archive(self):
        with Fixture() as fx:
            with self.assertRaises(um.ManifestError):
                build([(X86, fx.dir / "absent.tar.gz")])

    def test_directory_instead_of_archive(self):
        with Fixture() as fx:
            sub = fx.dir / "fleetd.tar.gz"
            sub.mkdir()
            with self.assertRaises(um.ManifestError):
                build([(X86, sub)])

    def test_empty_archive(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"")
            with self.assertRaises(um.ManifestError):
                build([(X86, path)])

    def test_oversize_archive_by_one_byte(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x" * 11)
            with self.assertRaises(um.ManifestError):
                um.build_manifest(
                    version="1.2.3",
                    seq=1,
                    min_protocol=1,
                    base_url=BASE,
                    entries=[(X86, path)],
                    max_archive_bytes=10,
                )
            ok = um.build_manifest(
                version="1.2.3",
                seq=1,
                min_protocol=1,
                base_url=BASE,
                entries=[(X86, path)],
                max_archive_bytes=11,
            )
            self.assertIn('"size": 11', ok)

    def test_no_targets(self):
        with self.assertRaises(um.ManifestError):
            build([])

    def test_too_many_targets(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            entries = [(f"t{i}", path) for i in range(um.MAX_TARGETS + 1)]
            with self.assertRaises(um.ManifestError):
                build(entries)
            build(entries[: um.MAX_TARGETS])

    def test_duplicate_target(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            with self.assertRaises(um.ManifestError):
                build([(X86, path), (X86, path)])

    def test_versions(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            for version in ["", "1.2", "v1.2.3", "1.2.3\n", "1.2.3 ", "01.2.3", "1.2.3+\"", "1.2.3+build.5", "1.2.3-rc.1+b", "x"]:
                with self.subTest(version=version):
                    with self.assertRaises(um.ManifestError):
                        build([(X86, path)], version=version)
            build([(X86, path)], version="1.2.3-rc.1")

    def test_seq(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            for seq in [0, -1, 2**64]:
                with self.subTest(seq=seq):
                    with self.assertRaises(um.ManifestError):
                        build([(X86, path)], seq=seq)
            build([(X86, path)], seq=2**64 - 1)

    def test_base_urls(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            bad = [
                "http://example.invalid/a",
                "https://",
                "",
                "https://user@example.invalid/a",
                "https://example.invalid/a\\b",
                "https://example.invalid/a b",
                "https://example.invalid/a\nb",
                "https://example.invalid/ ",
                "ftp://example.invalid/a",
                "https://example.invalid/a#b",
                "https://example.invalid/a?b",
                "https://example.invalid/a%23b",
                "https://example.invalid/" + "a" * 2100,
            ]
            for url in bad:
                with self.subTest(url=url):
                    with self.assertRaises(um.ManifestError):
                        build([(X86, path)], base_url=url)

    def test_base_url_trailing_slash(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            with self.assertRaises(um.ManifestError):
                build([(X86, path)], base_url=BASE + "/")

    def test_url_length_boundary(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            prefix = "https://e.invalid/"
            room = um.MAX_URL_BYTES - len(prefix) - len("/fleetd.tar.gz")
            build([(X86, path)], base_url=prefix + "a" * room)
            with self.assertRaises(um.ManifestError):
                build([(X86, path)], base_url=prefix + "a" * (room + 1))

    def test_manifest_cap(self):
        with Fixture() as fx:
            path = fx.archive("fleetd.tar.gz", b"x")
            with self.assertRaises(um.ManifestError):
                build([(X86, path)], max_manifest_bytes=100)

    def test_cli_refuses_a_target_without_equals(self):
        run = subprocess.run(
            [
                sys.executable,
                str(HERE / "update_manifest.py"),
                "--version", "1.2.3",
                "--seq", "1",
                "--base-url", BASE,
                "--target", "nothing",
                "--out", os.devnull,
            ],
            capture_output=True,
            text=True,
            timeout=60,
        )
        self.assertNotEqual(run.returncode, 0)


class ReleasesHost(unittest.TestCase):
    def test_public_host_builds_the_https_base(self):
        self.assertEqual(
            um.release_base_url("git.simonmalm.com", "simon/fleet-releases", "v0.5.1"),
            "https://git.simonmalm.com/simon/fleet-releases/releases/download/v0.5.1",
        )

    def test_hostile_hosts(self):
        bad = [
            "",
            " ",
            "http://git.example.org",
            "https://git.example.org",
            "git.example.org/",
            "git.example.org:443",
            "git.example.org:8443",
            "user@git.example.org",
            "user:pw@git.example.org",
            "git.example.org/simon",
            " git.example.org",
            "git.example.org ",
            "git.example.org\t",
            "git.example.org\r",
            "git.example.org\n",
            "git.example.org\r\nX: y",
            "git.example.org\u2028",
            "git.example.org\u0085",
            "g\u00eet.example.org",
            "GIT.example.org",
            "git.example.org.",
            ".example.org",
            "git..example.org",
            "-git.example.org",
            "git-.example.org",
            "git\\example.org",
            "[::1]",
            "a" * 64 + ".org",
            ("a" * 63 + ".") * 4 + "org",
        ]
        for host in bad:
            with self.subTest(host=host):
                with self.assertRaisesRegex(um.ManifestError, "^releases host is not a lowercase DNS name$"):
                    um.release_base_url(host, "simon/fleet-releases", "v0.5.1")

    def test_host_length_boundary(self):
        label = "a" * 63
        um.release_base_url(label + ".org", "simon/fleet-releases", "v0.5.1")
        longest = ".".join([label] * 3 + ["a" * 61])
        self.assertEqual(len(longest), 253)
        um.release_base_url(longest, "simon/fleet-releases", "v0.5.1")
        with self.assertRaises(um.ManifestError):
            um.release_base_url(longest + "a", "simon/fleet-releases", "v0.5.1")

    def test_hostile_repos_and_tags(self):
        for repo in ("", "simon", "simon/", "/x", "simon/a/b", "simon/a b", "simon/a\n", "simon/..", "simon/."):
            with self.subTest(repo=repo):
                with self.assertRaisesRegex(um.ManifestError, "^releases repo is not owner/name$"):
                    um.release_base_url("git.example.org", repo, "v0.5.1")
        for tag in ("", "0.5.1", "v0.5", "v0.5.1/x", "v0.5.1\n", "latest"):
            with self.subTest(tag=tag):
                with self.assertRaisesRegex(um.ManifestError, "^tag is not of the form vX.Y.Z$"):
                    um.release_base_url("git.example.org", "simon/fleet-releases", tag)

    def test_cli_prints_the_env_line_and_refuses_with_nonzero_exit(self):
        def cli(host):
            return subprocess.run(
                [sys.executable, str(HERE / "release_base_url.py"), host, "simon/fleet-releases", "v0.5.1"],
                capture_output=True,
                text=True,
                timeout=60,
            )
        ok = cli("git.simonmalm.com")
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(
            ok.stdout,
            "MANIFEST_BASE=https://git.simonmalm.com/simon/fleet-releases/releases/download/v0.5.1\n",
        )
        bad = cli("git.example.org\nMANIFEST_BASE=https://evil.example")
        self.assertNotEqual(bad.returncode, 0)
        self.assertEqual(bad.stdout, "")



def label(n):
    return "a" * n


UPDATE_HOST_ACCEPTS = {
    "update_host_accepts_rfc_1123_names": [
        "forge.example",
        "a.b",
        "localhost",
        "1forge.example",
        "x-y.e-x.example",
    ],
    "update_host_name_cap_holds_at_the_cap_and_one_byte_over": [
        ".".join([label(63)] * 3 + [label(61)]),
    ],
    "update_host_label_cap_holds_at_the_cap_and_one_byte_over": [
        label(63) + ".example",
    ],
}

UPDATE_HOST_REFUSES = {
    "update_host_refuses_an_ipv4_literal": ["192.0.2.1", "3232235777"],
    "update_host_refuses_an_ipv6_literal": ["[2001:db8::1]", "2001:db8::1"],
    "update_host_refuses_a_trailing_dot": ["forge.example."],
    "update_host_refuses_userinfo": ["user@forge.example"],
    "update_host_refuses_a_port": ["forge.example:443"],
    "update_host_refuses_uppercase": ["Forge.example"],
    "update_host_refuses_idn_and_non_ascii": ["f\u00f6rge.example", "xn--frge-ira.\u00e9xample"],
    "update_host_refuses_cr": ["forge.example\r"],
    "update_host_refuses_lf": ["forge.example\n"],
    "update_host_refuses_nel": ["forge.example\u0085"],
    "update_host_refuses_u2028": ["forge.example\u2028"],
    "update_host_refuses_whitespace": [" forge.example", "forge .example", "forge.example\t"],
    "update_host_refuses_an_empty_label": ["forge..example", ".forge.example"],
    "update_host_refuses_the_empty_string": [""],
    "update_host_refuses_hyphen_edges_and_other_bytes": [
        "-forge.example",
        "forge-.example",
        "forge_x.example",
        "forge.example/x",
        "forge\\x.example",
        "forge.example\0",
    ],
    "update_host_name_cap_holds_at_the_cap_and_one_byte_over": [
        ".".join([label(63)] * 3 + [label(62)]),
        ".".join([label(63)] * 3 + [label(60) + "\u00e9"]),
    ],
    "update_host_label_cap_holds_at_the_cap_and_one_byte_over": [label(64) + ".example"],
    "host_rs_ip_literals": [
        "10.0.0.1",
        "127.1",
        "0x7f000001",
        "2130706433",
        "0x",
        "[::1]",
        "[::1",
        "::1]",
        "::1",
    ],
    "host_rs_userinfo": ["user:pw@git.example.com", "@git.example.com"],
    "host_rs_port": ["git.example.com:8443", "git.example.com:"],
    "host_rs_wildcard": ["*.example.com", "exa*mple.com", "*"],
    "host_rs_empty": ["."],
    "host_rs_trailing_dots": ["git.example.com.."],
    "top_level_label_not_alphabetic": [
        "10.0.0.1",
        "127.0.0.1",
        "git.example.123",
        "git.example.1a",
        "git.example.a1",
        "git.ex-ample",
    ],
}


class UpdateHostParity(unittest.TestCase):
    """Rows of the Rust `UpdateHost::parse` tests in crates/fleet-proto/src/lib.rs, and the
    refuse rows of crates/fleet-core/tests/it/host.rs that `UpdateHost::parse` also refuses."""

    def test_rust_accept_rows(self):
        for name, rows in UPDATE_HOST_ACCEPTS.items():
            for host in rows:
                with self.subTest(rust_test=name, host=host):
                    self.assertEqual(
                        um.release_base_url(host, "simon/fleet-releases", "v0.5.1"),
                        f"https://{host}/simon/fleet-releases/releases/download/v0.5.1",
                    )

    def test_rust_refuse_rows(self):
        for name, rows in UPDATE_HOST_REFUSES.items():
            for host in rows:
                with self.subTest(rust_test=name, host=host):
                    with self.assertRaisesRegex(um.ManifestError, "^releases host is not a lowercase DNS name$"):
                        um.release_base_url(host, "simon/fleet-releases", "v0.5.1")

    def test_cap_rows_measure_bytes(self):
        at = UPDATE_HOST_ACCEPTS["update_host_name_cap_holds_at_the_cap_and_one_byte_over"][0]
        self.assertEqual(len(at.encode()), um.MAX_HOST_BYTES)
        over, wide = UPDATE_HOST_REFUSES["update_host_name_cap_holds_at_the_cap_and_one_byte_over"]
        self.assertEqual(len(over.encode()), um.MAX_HOST_BYTES + 1)
        self.assertLessEqual(len(wide), um.MAX_HOST_BYTES)
        self.assertGreater(len(wide.encode()), um.MAX_HOST_BYTES)

    def test_limits_match_rust(self):
        source = (HERE.parent.parent / "crates" / "fleet-proto" / "src" / "lib.rs").read_text()
        self.assertIn(f"pub const MAX_UPDATE_HOST_BYTES: usize = {um.MAX_HOST_BYTES};", source)
        self.assertIn(f"pub const MAX_UPDATE_HOST_LABEL_BYTES: usize = {um.MAX_HOST_LABEL_BYTES};", source)


if __name__ == "__main__":
    unittest.main()
