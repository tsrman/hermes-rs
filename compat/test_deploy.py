"""Static and tool-assisted validation tests for Docker and OS service artifacts."""

from __future__ import annotations

import configparser
import pathlib
import plistlib
import re
import shutil
import subprocess
import unittest


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


def _workspace_msrv() -> str:
    cargo_toml = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'rust-version\s*=\s*"([^"]+)"', cargo_toml)
    if not match:
        raise AssertionError("rust-version not found in root Cargo.toml")
    return match.group(1)


class DockerArtifactsTest(unittest.TestCase):
    def test_dockerfile_structure_and_hardening(self) -> None:
        text = (REPO_ROOT / "Dockerfile").read_text(encoding="utf-8")
        msrv = _workspace_msrv()
        self.assertIn(f"ARG RUST_VERSION={msrv}", text)
        self.assertIn("ARG HSR_FEATURES=", text)
        self.assertIn("cargo build --release --locked -p hermes-cli", text)
        self.assertIn("USER 10001:10001", text)
        self.assertIn("STOPSIGNAL SIGTERM", text)
        self.assertIn("HEALTHCHECK", text)
        self.assertIn("/health", text)
        self.assertIn('ENTRYPOINT ["hsr"]', text)
        self.assertIn('CMD ["gateway", "run", "--host", "0.0.0.0"]', text)

    def test_dockerignore_excludes_build_and_secrets(self) -> None:
        lines = {
            line.strip()
            for line in (REPO_ROOT / ".dockerignore").read_text(encoding="utf-8").splitlines()
            if line.strip() and not line.strip().startswith("#")
        }
        for required in (".git", "target", ".env", "audit"):
            self.assertIn(required, lines)
        for must_not_ignore in ("Cargo.toml", "Cargo.lock", "crates"):
            self.assertNotIn(must_not_ignore, lines)

    def test_compose_yaml_security_defaults(self) -> None:
        text = (REPO_ROOT / "compose.yaml").read_text(encoding="utf-8")
        try:
            import yaml  # type: ignore[import-untyped]
        except ImportError:
            yaml = None

        if yaml is not None:
            data = yaml.safe_load(text)
            self.assertIsInstance(data, dict)
            services = data["services"]
            gw = services["hsr-gateway"]
            self.assertTrue(gw["read_only"])
            self.assertTrue(gw["init"])
            self.assertIn("ALL", gw["cap_drop"])
            self.assertIn("no-new-privileges:true", gw["security_opt"])
            self.assertTrue(
                any(str(p).startswith("127.0.0.1:") for p in gw["ports"]),
                "hsr-gateway must bind to 127.0.0.1 on the host by default",
            )
            cron = services["hsr-cron"]
            self.assertIn("cron", cron["profiles"])
            self.assertTrue(cron["read_only"])
            self.assertIn("ALL", cron["cap_drop"])
        else:
            self.assertIn("hsr-gateway:", text)
            self.assertIn("127.0.0.1:", text)
            self.assertIn("read_only: true", text)
            self.assertIn("no-new-privileges:true", text)
            self.assertIn("hsr-cron:", text)

    def test_docker_workflow_yaml_parses(self) -> None:
        path = REPO_ROOT / ".github" / "workflows" / "docker.yml"
        text = path.read_text(encoding="utf-8")
        self.assertIn("build-and-smoke:", text)
        self.assertIn("publish-arch:", text)
        self.assertIn("publish:", text)
        self.assertIn("ghcr.io", text)
        self.assertIn("linux/amd64", text)
        self.assertIn("linux/arm64", text)
        self.assertIn("ubuntu-24.04-arm", text)
        self.assertIn("imagetools create", text)
        try:
            import yaml  # type: ignore[import-untyped]
        except ImportError:
            return
        parsed = yaml.safe_load(text)
        self.assertIsInstance(parsed, dict)
        self.assertIn("jobs", parsed)

        jobs = parsed["jobs"]
        expected = {"standard": ("", ""), "embedded": ("embedded-python", "-embedded")}
        for job in ("build-and-smoke", "publish-arch"):
            variants = {
                entry["variant"]: (entry["features"], entry["suffix"])
                for entry in jobs[job]["strategy"]["matrix"]["include"]
                if "variant" in entry
            }
            self.assertEqual(variants, expected, job)
            build = next(
                step for step in jobs[job]["steps"]
                if step.get("uses", "").startswith("docker/build-push-action@")
            )
            self.assertEqual(
                build["with"]["build-args"], "HSR_FEATURES=${{ matrix.features }}", job
            )
        self.assertEqual(
            {e["variant"]: e["suffix"] for e in jobs["publish"]["strategy"]["matrix"]["include"]},
            {name: suffix for name, (_, suffix) in expected.items()},
        )
        # Every published tag carries the suffix, so the variants never overwrite each other.
        tags = re.findall(r'-t "\$\{image\}:([^"]+)"', text)
        self.assertEqual(len(tags), 4)
        for tag in tags:
            self.assertTrue(tag.endswith("${SUFFIX}"), tag)
        # The broker shares the repository, so its tags need a suffix of their own.
        self.assertIn('echo "${image}:${tag}-broker"', text)
        self.assertEqual(jobs["publish-broker"]["needs"], ["broker-smoke", "publish"])
        self.assertEqual(jobs["publish-broker"]["if"], jobs["publish"]["if"])


class SystemdUnitsTest(unittest.TestCase):
    USER_UNITS = (
        "deploy/systemd/user/hsr-gateway.service",
        "deploy/systemd/user/hsr-owner.service",
        "deploy/systemd/user/hsr-cron.service",
        "deploy/systemd/user/hsr-cron.timer",
    )
    SYSTEM_UNITS = ("deploy/systemd/system/hsr-gateway.service",)

    def _parse_unit(self, rel_path: str) -> configparser.ConfigParser:
        parser = configparser.ConfigParser(interpolation=None, strict=False)
        parser.optionxform = str  # type: ignore[assignment]
        parser.read(REPO_ROOT / rel_path, encoding="utf-8")
        return parser

    def test_systemd_services_have_required_directives(self) -> None:
        expected_exec = {
            "deploy/systemd/user/hsr-gateway.service": "gateway run",
            "deploy/systemd/user/hsr-owner.service": "owner",
            "deploy/systemd/user/hsr-cron.service": "cron tick",
            "deploy/systemd/system/hsr-gateway.service": "gateway run",
        }
        for rel, subcmd in expected_exec.items():
            cfg = self._parse_unit(rel)
            self.assertIn("Unit", cfg, rel)
            self.assertIn("Service", cfg, rel)
            svc = cfg["Service"]
            self.assertIn(subcmd, svc.get("ExecStart", ""), rel)
            self.assertEqual(svc.get("NoNewPrivileges"), "yes", rel)
            self.assertEqual(svc.get("PrivateTmp"), "yes", rel)
            self.assertEqual(svc.get("UMask"), "0077", rel)
            if svc.get("Type") != "oneshot":
                self.assertEqual(svc.get("KillSignal"), "SIGTERM", rel)
                self.assertEqual(svc.get("Restart"), "on-failure", rel)

        sys_svc = self._parse_unit("deploy/systemd/system/hsr-gateway.service")["Service"]
        self.assertEqual(sys_svc.get("User"), "hsr")
        self.assertEqual(sys_svc.get("ProtectSystem"), "strict")
        self.assertEqual(sys_svc.get("ProtectHome"), "yes")
        self.assertIn("HSR_HOME=/var/lib/hsr/profile", sys_svc.get("Environment", ""))

    def test_systemd_cron_timer(self) -> None:
        cfg = self._parse_unit("deploy/systemd/user/hsr-cron.timer")
        self.assertIn("Timer", cfg)
        self.assertIn("Install", cfg)
        self.assertEqual(cfg["Timer"].get("Unit"), "hsr-cron.service")
        self.assertEqual(cfg["Timer"].get("Persistent"), "true")
        self.assertEqual(cfg["Install"].get("WantedBy"), "timers.target")

    def test_systemd_analyze_verify_syntax(self) -> None:
        if not shutil.which("systemd-analyze"):
            self.skipTest("systemd-analyze is not installed")
        for rel in (*self.USER_UNITS, *self.SYSTEM_UNITS):
            proc = subprocess.run(
                ["systemd-analyze", "verify", "--man=no", str(REPO_ROOT / rel)],
                capture_output=True,
                text=True,
                check=False,
            )
            # Ignore missing binary/user/env-file warnings on CI hosts without /usr/local/bin/hsr.
            syntax_errors = [
                line
                for line in (proc.stdout + "\n" + proc.stderr).splitlines()
                if any(
                    marker in line
                    for marker in (
                        "Unknown key name",
                        "Unknown section",
                        "Failed to parse",
                        "Invalid section",
                        "Missing '='",
                    )
                )
            ]
            self.assertEqual(syntax_errors, [], f"{rel}: {syntax_errors}")


class LaunchdAndWindowsArtifactsTest(unittest.TestCase):
    def test_launchd_plists_parse_and_avoid_tilde(self) -> None:
        expected = {
            "deploy/launchd/com.hermes-rs.gateway.plist": ("com.hermes-rs.gateway", ["gateway", "run"]),
            "deploy/launchd/com.hermes-rs.owner.plist": ("com.hermes-rs.owner", ["owner"]),
            "deploy/launchd/com.hermes-rs.cron.plist": ("com.hermes-rs.cron", ["cron", "tick"]),
        }
        for rel, (label, args_tail) in expected.items():
            raw = (REPO_ROOT / rel).read_bytes()
            data = plistlib.loads(raw)
            self.assertEqual(data["Label"], label)
            argv = data["ProgramArguments"]
            self.assertTrue(argv[0].startswith("/"), f"{rel}: ProgramArguments[0] must be absolute")
            self.assertEqual(argv[1:], args_tail)
            for key in ("StandardOutPath", "StandardErrorPath"):
                self.assertNotIn("~", data[key], f"{rel}: launchd does not expand '~' in {key}")
            if rel.endswith("cron.plist"):
                self.assertGreaterEqual(int(data["StartInterval"]), 60)
            else:
                self.assertTrue(data["RunAtLoad"])
                self.assertIn("KeepAlive", data)

    def test_windows_powershell_scripts_present_and_well_formed(self) -> None:
        install = (REPO_ROOT / "deploy/windows/install-services.ps1").read_text(encoding="utf-8")
        uninstall = (REPO_ROOT / "deploy/windows/uninstall-services.ps1").read_text(encoding="utf-8")
        for needle in (
            "Register-ScheduledTask",
            "conhost.exe",
            "--headless",
            "gateway run",
            "owner",
            "cron tick",
            "HermesRs-Gateway",
            "HermesRs-Owner",
            "HermesRs-Cron",
        ):
            self.assertIn(needle, install)
        self.assertIn("Unregister-ScheduledTask", uninstall)
        self.assertIn("Stop-ScheduledTask", uninstall)


if __name__ == "__main__":
    unittest.main()
