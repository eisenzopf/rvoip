from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import sys
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[2]
SCRIPT = Path(__file__).with_name("run_checks.py")
SPEC = importlib.util.spec_from_file_location("run_checks", SCRIPT)
assert SPEC and SPEC.loader
run_checks = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = run_checks
SPEC.loader.exec_module(run_checks)


class RunChecksTests(unittest.TestCase):
    def test_webrtc_runtime_executes_relay_and_direct_media_proofs(self) -> None:
        commands = [row[0] for row in run_checks.specialty_commands("webrtc-runtime", ROOT)]
        base = ["cargo", "run", "--locked", "-p", "rvoip-webrtc", "--example", "turn_ice", "--"]
        self.assertIn(base, commands)
        self.assertIn([*base, "--direct"], commands)
        self.assertIn(["cargo", "test", "--locked", "-p", "rvoip-webrtc", "--test", "turn_relay_e2e"], commands)

    def test_package_arguments_reject_shell_metacharacters(self) -> None:
        with self.assertRaises(run_checks.CheckError):
            run_checks.package_args("safe; touch compromised")

    def test_shard_test_and_clippy_are_independent_commands(self) -> None:
        tests = run_checks.shard_test_commands("alpha,beta")
        clippy = run_checks.shard_clippy_commands("alpha,beta")
        self.assertEqual(len(tests), 1)
        self.assertEqual(tests[0][0][0:2], ["cargo", "test"])
        self.assertEqual(len(clippy), 1)
        self.assertEqual(clippy[0][0][0:2], ["cargo", "clippy"])

    def test_sip_core_and_integration_commands_are_independent(self) -> None:
        core = run_checks.sip_core_commands()
        integration = run_checks.sip_integration_commands("beta,alpha")
        self.assertIn("--lib", core[0][0])
        self.assertNotIn("--tests", core[0][0])
        self.assertEqual(
            integration[0][0],
            [
                "cargo",
                "test",
                "--locked",
                "-p",
                "rvoip-sip",
                "--features",
                "test-hooks",
                "--test",
                "alpha",
                "--test",
                "beta",
            ],
        )

    def test_pr_sip_core_and_clippy_are_independent_lanes(self) -> None:
        core = run_checks.sip_core_commands()
        clippy = run_checks.sip_clippy_commands()
        self.assertEqual(len(core), 1)
        self.assertEqual(core[0][0][0:2], ["cargo", "test"])
        self.assertEqual(len(clippy), 1)
        self.assertEqual(clippy[0][0][0:2], ["cargo", "clippy"])
        self.assertIn("--all-targets", clippy[0][0])

    def test_sip_fixture_lane_prebuilds_examples_in_the_shared_target(self) -> None:
        root = Path("/workspace")
        commands = run_checks.sip_fixture_commands(
            "cancel_integration,blind_transfer_integration",
            "cancel_bob,cancel_alice",
            root,
        )
        self.assertEqual(commands[0][0][0:2], ["cargo", "build"])
        self.assertEqual(
            commands[0][0][-4:],
            ["--example", "cancel_alice", "--example", "cancel_bob"],
        )
        self.assertEqual(commands[1][0][0:2], ["cargo", "test"])
        self.assertEqual(
            commands[1][2]["RVOIP_SIP_PREBUILT_EXAMPLE_DIR"],
            "/workspace/target/debug/examples",
        )

    def test_every_sip_lane_builds_with_test_hooks(self) -> None:
        # Test-hooks-gated SIP tests and fixtures are compiled out otherwise.
        root = Path("/workspace")
        commands = [
            *run_checks.sip_core_commands(),
            *run_checks.sip_clippy_commands(),
            *run_checks.sip_integration_commands("alpha"),
            *run_checks.sip_fixture_commands("alpha", "alpha_example", root),
        ]
        for argv, _, _ in commands:
            self.assertIn("test-hooks", argv[argv.index("--features") + 1], argv)
        shard = run_checks.shard_test_commands("rvoip-sip,rvoip-sip-dialog")[0][0]
        self.assertIn("rvoip-sip/test-hooks", shard)
        other = run_checks.shard_test_commands("rvoip-sip-dialog")[0][0]
        self.assertNotIn("--features", other)

    def test_sip_target_arguments_reject_shell_metacharacters(self) -> None:
        with self.assertRaises(run_checks.CheckError):
            run_checks.sip_integration_commands("safe; touch compromised")
        with self.assertRaises(run_checks.CheckError):
            run_checks.sip_fixture_commands("safe", "unsafe;example", Path("/workspace"))

    def test_example_smoke_preserves_the_hardware_free_matrix(self) -> None:
        commands = run_checks.specialty_commands("examples-smoke", Path("/workspace"))
        self.assertEqual(len(commands), 11)
        self.assertEqual(sum(command[0][0:2] == ["cargo", "build"] for command in commands), 5)
        self.assertEqual(
            sum(any("run_demo.sh" in value for value in command[0]) for command in commands),
            5,
        )
        sip_policy = run_checks.specialty_commands(
            "example-smoke--15-sip-policy", Path("/workspace")
        )
        self.assertEqual(
            sip_policy,
            [
                (
                    [
                        "cargo",
                        "test",
                        "--release",
                        "--locked",
                        "--features",
                        "edge-load",
                        "--bin",
                        "policy-edge-load",
                        "--test",
                        "demos",
                        "--test",
                        "edge_staging",
                    ],
                    Path("/workspace/examples/15-sip-policy"),
                    None,
                )
            ],
        )
        self.assertIn(sip_policy[0], commands)

    def test_example_smoke_partition_runs_one_release_demo(self) -> None:
        commands = run_checks.specialty_commands(
            "example-smoke--07-secure-call-srtp", Path("/workspace")
        )
        self.assertEqual(len(commands), 2)
        self.assertEqual(commands[0][0], ["cargo", "build", "--release", "--locked"])
        self.assertEqual(commands[1][0], ["timeout", "120", "./run_demo.sh"])
        self.assertEqual(
            commands[0][1], Path("/workspace/examples/07-secure-call-srtp")
        )

    def test_vcon_gate_contains_live_store_and_boundary_checks(self) -> None:
        commands = run_checks.specialty_commands("vcon-postgres", Path("/workspace"))
        argv = [item[0] for item in commands]
        self.assertTrue(any("rvoip-vcon-postgres" in command for command in argv))
        self.assertTrue(any("e2e_full_stack" in command for command in argv))
        self.assertTrue(any("voip-3" in command for command in argv))

    def test_facade_bundle_parts_cover_the_whole_gate_once(self) -> None:
        whole = run_checks.specialty_commands("facade-feature-bundles", ROOT)
        parts = [
            command
            for gate in ("facade-feature-bundles--part-1", "facade-feature-bundles--part-2")
            for command in run_checks.specialty_commands(gate, ROOT)
        ]
        self.assertEqual(sorted(map(str, parts)), sorted(map(str, whole)))
        self.assertEqual(len(parts), len(whole))
        spec = importlib.util.spec_from_file_location("pr_plan_for_parts", ROOT / "scripts/ci/pr_plan.py")
        assert spec and spec.loader
        plan = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = plan
        spec.loader.exec_module(plan)
        self.assertEqual(
            plan.expand_specialty_parts(["facade-feature-bundles", "rustdoc"]),
            ["facade-feature-bundles--part-1", "facade-feature-bundles--part-2", "rustdoc"],
        )

    def test_facade_bundle_gate_is_manifest_derived_and_disables_defaults(self) -> None:
        commands = run_checks.specialty_commands(
            "facade-feature-bundles", ROOT
        )
        self.assertEqual(
            commands[0][0],
            [
                "python3",
                "scripts/ci/check_facade_feature_bundles.py",
                "--verify-resolved",
            ],
        )
        with (ROOT / "crates/rvoip/Cargo.toml").open("rb") as handle:
            manifest = tomllib.load(handle)
        expected = [
            row["feature"]
            for row in manifest["package"]["metadata"]["rvoip"]["feature-bundles"]
        ]
        cargo_commands = [command[0] for command in commands[1:]]
        self.assertEqual([command[-1] for command in cargo_commands], expected)
        for command in cargo_commands:
            self.assertEqual(command[0:2], ["cargo", "test"])
            self.assertIn("--no-default-features", command)
            self.assertIn("--locked", command)
            self.assertIn("--lib", command)

    def test_amazon_connect_gate_compiles_the_optional_control_plane(self) -> None:
        commands = run_checks.specialty_commands(
            "amazon-connect-aws-control", Path("/workspace")
        )
        self.assertEqual(len(commands), 2)
        self.assertIn("aws-control", commands[0][0])
        self.assertIn("rvoip-amazon-connect", commands[0][0])
        self.assertIn("--all-features", commands[1][0])
        self.assertIn(
            "/workspace/examples/13-sip-to-amazon-connect/Cargo.toml",
            commands[1][0],
        )

    def test_otel_gate_compiles_the_optional_exporter(self) -> None:
        commands = run_checks.specialty_commands("infra-otel", Path("/workspace"))
        self.assertEqual(len(commands), 1)
        self.assertIn("rvoip-infra-common", commands[0][0])
        self.assertIn("otel", commands[0][0])
        self.assertIn("--all-targets", commands[0][0])

    def test_browser_gate_requires_chromium_webtransport(self) -> None:
        commands = run_checks.specialty_commands("browser-smoke", Path("/workspace"))
        npm_test = next(command for command in commands if command[0] == ["npm", "test"])
        self.assertEqual(npm_test[2]["RVOIP_WT_SMOKE"], "1")

    def test_codec_gate_runs_what_the_default_feature_shards_compile_out(self) -> None:
        # Every crate whose feature-gated codec tests the shards compile out.
        # Adding one here is the point of the list; the count is derived from
        # it rather than written down, because the previous hard-coded 4 went
        # stale the moment rvoip-sip was added and left this test failing on
        # every run until someone read the assertion rather than the summary.
        expected_packages = (
            "rvoip-codec-core",
            "rvoip-media-core",
            "rvoip-sip",
            "rvoip-core",
        )
        # One gate per package, so no gate carries more than one package's
        # worth of `--all-features` building. The combined gate timed out.
        self.assertEqual(
            sorted(run_checks.CODEC_FEATURE_GATES.values()),
            sorted(expected_packages),
        )
        for gate, package in run_checks.CODEC_FEATURE_GATES.items():
            if package == "rvoip-sip":
                # Sharded; see test_sip_codec_shards_cover_the_whole_gate_once.
                continue
            with self.subTest(gate=gate):
                commands = run_checks.specialty_commands(gate, Path("/workspace"))
                argv = [item[0] for item in commands]
                # Exactly this package's test and clippy, and nothing else:
                # a gate that quietly grew a second package would restore the
                # timeout this split exists to remove.
                self.assertEqual(len(argv), 2)
                # Every command turns the optional features on. A command here
                # limited to the defaults duplicates the shard and proves
                # nothing. `rvoip-sip` names them instead of asking for all,
                # because "all" includes the release-only perf harness.
                for command in argv:
                    if package == "rvoip-sip":
                        self.assertIn("--features", command)
                        self.assertIn(run_checks.NON_PERF_SIP_FEATURES, command)
                        self.assertNotIn("--all-features", command)
                    else:
                        self.assertIn("--all-features", command)
                # Exact list membership, not a substring match, so
                # "rvoip-core" does not also claim rvoip-codec-core's rows.
                owned = [command for command in argv if package in command]
                self.assertEqual(len(owned), 2)
                self.assertEqual(
                    sorted(command[1] for command in owned), ["clippy", "test"]
                )

    def test_sip_codec_shards_cover_the_whole_gate_once(self) -> None:
        # The four rvoip-sip shards together run exactly what the single gate
        # ran: one clippy over every target, the library, binary and example
        # tests once, and every eligible test target in exactly one shard.
        commands = [
            command
            for gate in run_checks.CODEC_FEATURE_SIP_SHARDS
            for command, _, _ in run_checks.specialty_commands(gate, ROOT)
        ]
        for command in commands:
            self.assertIn("--features", command)
            self.assertIn(run_checks.NON_PERF_SIP_FEATURES, command)
            self.assertNotIn("--all-features", command)
            self.assertEqual(command[command.index("-p") + 1], "rvoip-sip")
        clippy = [command for command in commands if command[1] == "clippy"]
        tests = [command for command in commands if command[1] == "test"]
        self.assertEqual(len(clippy), 1)
        self.assertIn("--all-targets", clippy[0])
        self.assertEqual(len(tests), run_checks.CODEC_FEATURE_SIP_TEST_PARTITIONS)
        for flag in ("--lib", "--bins", "--examples"):
            self.assertEqual(sum(flag in command for command in tests), 1)
        self.assertFalse(any("--tests" in command for command in tests))
        selected = [
            command[index + 1]
            for command in tests
            for index, value in enumerate(command)
            if value == "--test"
        ]
        expected = run_checks.codec_sip_test_targets(ROOT)
        self.assertEqual(sorted(selected), expected)
        self.assertEqual(len(selected), len(set(selected)))
        # perf-only targets stay out; generated-validation targets stay in.
        self.assertNotIn("perf_call_setup_cps", expected)
        self.assertIn("generated_sip_compliance", expected)
        # The 8-minute audio round trip does not share a shard's run time.
        heavy = next(command for command in tests if "audio_roundtrip_integration" in command)
        self.assertEqual(heavy.count("--test"), 1)

    def test_policy_job_checks_the_examples_lockfile_like_release_preparation(self) -> None:
        commands = [command for command, _, _ in run_checks.policy_commands()]
        self.assertIn(list(run_checks.EXAMPLES_LOCK_COMMAND), commands)
        script = run_checks.EXAMPLES_LOCK_COMMAND[2]
        self.assertIn("--manifest-path examples/Cargo.toml", script)
        self.assertIn("--locked", script)
        release = (ROOT / "scripts/release.py").read_text()
        self.assertIn('Path("examples/Cargo.toml")', release)

    def test_policy_job_validates_shipped_sip_rule_provenance(self) -> None:
        commands = [command for command, _, _ in run_checks.policy_commands()]
        self.assertIn(["python3", "scripts/ci/check_sip_policy_provenance.py"], commands)
        self.assertIn(["python3", "scripts/ci/verify_sip_policy_crowdsec.py"], commands)

    def test_sip_codec_gate_names_every_feature_except_the_perf_harness(self) -> None:
        # Derived from the manifest rather than restated, so adding a feature
        # to rvoip-sip fails here instead of silently going ungated -- the
        # same staleness that let the hard-coded package count above rot.
        manifest = ROOT / "crates/sip/rvoip-sip/Cargo.toml"
        with manifest.open("rb") as handle:
            features = tomllib.load(handle)["features"]
        expected = sorted(
            name
            for name in features
            if name != "default" and not name.startswith("perf")
        )
        self.assertEqual(run_checks.NON_PERF_SIP_FEATURES.split(","), expected)
        # The exclusion is the perf harness and nothing else. If rvoip-sip
        # ever stops having one, this gate should go back to --all-features.
        self.assertTrue(any(name.startswith("perf") for name in features))

    def test_shards_alone_never_reach_the_optional_codecs(self) -> None:
        # The reason the gate above exists, asserted rather than assumed: the
        # shard that owns rvoip-codec-core builds it with its default features,
        # which is g711 only. Should the shards ever gain --all-features, this
        # fails and the specialty gate becomes removable.
        for commands in (
            run_checks.shard_commands("rvoip-codec-core,rvoip-media-core"),
            run_checks.shard_test_commands("rvoip-codec-core"),
        ):
            for command, _, _ in commands:
                self.assertNotIn("--all-features", command)

    def test_rustdoc_gate_runs_the_release_catalog_command_verbatim(self) -> None:
        # #315: the release gate `build.rustdoc` denies rustdoc warnings and no
        # PR check built documentation, so a broken intra-doc link first
        # failed at release qualification. The PR gate must run the same
        # argv; deriving the expectation from the catalog makes drift fail.
        catalog = json.loads((ROOT / "scripts/release/gates.json").read_text())
        release_gate = next(
            gate for gate in catalog["gates"] if gate["id"] == "build.rustdoc"
        )
        commands = run_checks.specialty_commands("rustdoc", Path("/workspace"))
        self.assertEqual(len(commands), 1)
        argv, cwd, env = commands[0]
        self.assertEqual(argv, release_gate["command"])
        self.assertIsNone(cwd)
        self.assertIsNone(env)
        self.assertIn("RUSTDOCFLAGS=-D warnings", argv)
        for flag in ("--locked", "--workspace", "--all-features", "--no-deps"):
            self.assertIn(flag, argv)

    def test_release_tooling_gate_owns_proxy_harness_tests(self) -> None:
        commands = run_checks.specialty_commands("release-tooling", Path("/workspace"))
        argv = [item[0] for item in commands]
        self.assertIn("scripts/test_render_qualification_reports.py", argv[0])
        self.assertIn(
            "crates/sip/rvoip-sip/scripts/test_beta_attestation.py", argv[1]
        )
        self.assertIn(
            "crates/sip/rvoip-sip/scripts/test_beta_gate_source.py", argv[1]
        )
        self.assertIn(
            [
                "python3",
                "-m",
                "unittest",
                "discover",
                "-s",
                "crates/sip/sip-proxy/tests/interop/scripts",
                "-p",
                "test_*.py",
            ],
            argv,
        )


if __name__ == "__main__":
    unittest.main()
