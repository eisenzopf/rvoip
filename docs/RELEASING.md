# Unified Workspace Release

All 50 publishable workspace crates use `[workspace.package].version` and ship
together. `scripts/release.sh` is the only release authority; it discovers the
package graph from Cargo metadata and publishes normal/build dependencies
before their dependents.

Feature maturity remains independent of package version. In particular, the
SIP surface has release-gated beta evidence while other optional surfaces may
remain experimental.

## Choose the release path

Use **`release-patch-smoke`** for a patch such as `0.5.1` when you want the
regular correctness checks without the extended release campaign. It runs
workspace crate unit, integration, regression, and example tests; standalone
example tests; workspace and SIP doc tests; direct ICE and TURN relay tests
and runnable examples; formatting, Clippy, feature-bundle builds, and package
inventory checks. Tests requiring an explicit ignored-test opt-in remain separate.

This path uses GitHub-hosted runners. It does **not** start EC2 benchmark,
load, soak, long fuzz, or external interoperability jobs. The protected publisher
builds and verifies every final crate archive once, before publishing; this
shorter qualification does not duplicate that build. Compilation still takes
time. Reports explicitly mark
performance qualification **NOT RUN**; passing this profile does not claim
full release qualification.

For feature or breaking releases (`X.Y.0` or `X.0.0`), use the full path below.
Patch releases can also select the full path. Publication rejects the shorter
profile for a version whose patch component is zero.

### Shorter patch release, step by step

1. Select a commit on `main` with passing CI. In GitHub Actions, run
   **Release qualification** with that commit, `profile=release-patch-smoke`,
   and `first_candidate=true`.
2. When it passes, run **Prepare release PR** with your patch version, the
   same candidate, and its qualification run ID. On the release branch, write
   the notes' `RELEASE-NOTES-TODO` placeholders (summary, Highlights,
   Compatibility), add entries for any pull request the PR body lists as having
   no fragment, and review the reduced test scope. Merge the version PR after
   CI, including the release-notes finality check, passes.
3. Run **Release qualification** on the merged release commit with the same
   `release-patch-smoke` profile, `first_candidate=false`, and the first run's
   ID in `prior_run_id`. Only evidence with exactly matching inputs is reused;
   changed or failed gates run again.
4. Run **Publish protected release** with the patch version, the final
   qualification run ID, and `execute=true`. Complete the existing
   `release-publish` environment approval if required. Package builds, archive
   hashes, signed qualification evidence, and exact-commit checks still apply.
5. Open the GitHub release's gate report and qualification summary for the
   tested commit, commands, results, and fresh/reused counts. The performance
   report says **NOT RUN**. The qualification workflow retains the individual
   test logs and receipts needed to reproduce or diagnose each gate.

No benchmark dispatch or prior full-release evidence is needed for this path.

## Full release day

A patch release takes about four hours of machine time and one human
approval. No qualification runs on a schedule; the EC2 fanout runs only on
release day:

1. Pick a `main` commit `C`. Dispatch **Release qualification** on `C` twice,
   at the same time: `profile=remote-release` (with
   `prior_run_id=<the previous release's qualification run>`, so gates whose
   exact inputs did not change are reused) and `profile=bench-release`, for a
   patch or a minor release alike. It confirms the recorded R of each row and
   runs a light `minor-lite` search only for rows without one. The full
   `bench-minor` search is on demand.
2. When the `remote-release` run is green, dispatch **Prepare release PR**
   with `candidate=C` and `qualification_run_id=<that run>`.
3. The bump PR's PR Gate starts by itself (with the release App; without it,
   approve the held PR Gate run Prepare links to, see "Without the App") and
   also checks that the changelog and release notes are final. Merge it with a merge commit once it and the
   benchmark are green.
4. Dispatch **Release qualification** with `profile=release-patch` (or
   `release-minor`), `candidate=<the bump PR's head commit>`,
   `first_candidate=false` and `prior_run_id=<C's qualification run>,<bench run>`. It
   reuses every receipt and runs only the bookkeeping gates.
5. Dispatch **Publish protected release** with that run and `execute=true`,
   and approve the `release-publish` environment once.

## Change fragments

Each pull request that changes behaviour adds `changes/<pr>.md`
(`changes/README.md` has the format). The PR Gate validates every fragment.
Prepare appends them to `## Unreleased` in `CHANGELOG.md` and deletes them.
Fragments are the only source of entries: Prepare warns, in its log and in the
release PR's body, about every pull request merged since the last release tag
that has no fragment (release PRs excepted). The warning does not stop the
release; add an entry by hand on the release branch where a user would notice
the change.

## Release notes

`docs/release/RELEASE_NOTES_NEXT.md` has five marked blocks.
`scripts/release/notes.py assemble` (run by Prepare) rewrites each one for the
release it prepares, so the notes never carry the previous release's text:

| Block | What Prepare writes |
| --- | --- |
| `generated:changes` | This release's fragments under one "Changes in this release" heading, and nothing else. |
| `generated:qualification` | The record from the candidate's qualification run (candidate SHA, profile, gate count, run link) when `qualification_run_id` is given; otherwise a `**Pending.** RELEASE-NOTES-TODO` placeholder. |
| `hand-written:summary` | A `RELEASE-NOTES-TODO` placeholder with the crate count this tree publishes (`EXPECTED_PACKAGE_COUNT` in `scripts/release.py`) and the Rust requirement. |
| `hand-written:highlights` | A `RELEASE-NOTES-TODO` placeholder. |
| `hand-written:compatibility` | A `RELEASE-NOTES-TODO` placeholder. |

A hand-written block is reset only when it still holds the text the last
release tag published (or is empty or a placeholder). Prose written on `main`
for this release before Prepare runs is kept. Text outside the blocks (the
heading, release checks, performance and interoperability boundaries, the
standing upgrade note) stays and moves to the new version with the rest of the
active release metadata.

`scripts/release.py notes-final`, which the release PR's PR Gate and
publication run, rejects notes that still contain `RELEASE-NOTES-TODO` or
`**Pending.**`, or that give a public crate count ("all N public crates")
other than the tree's. A release PR therefore cannot merge until a person has
written the summary, Highlights and Compatibility on its branch.

## Prepare

Nothing in `docs/release/RELEASE_NOTES_NEXT.md` needs editing before Prepare
(see "Release notes" above); write the hand-written blocks on the release
branch, or on `main` beforehand if you prefer. If the selected profile differs
from the last release's, update the release checks, performance and
interoperability sections to say which checks it runs, preserving historical
benchmark and interoperability versions. The version bump moves the heading to
the target version; it skips the marked blocks, so a qualification record that
names the target version, or a change entry that cites an older version, is
left as written.

Use the **Prepare release PR** workflow with the next version, for example
`0.4.0`, and the candidate commit (default: the head of `main`). It branches
from the candidate, assembles the change fragments, runs the unified
preparation and release-tooling tests, runs the evidence-helper suite against
the generated tree, and opens the release pull request. Atomic preparation
preserves existing file permission modes, including executable release
wrappers. The release PR must pass the normal `PR Gate`; it is never pushed
directly to `main`.

Preparation moves every live reference to the new version: dependency
examples, badges, docs.rs links, and "this release" prose. It leaves lines
that cite the old version as release evidence or history, for example the
published release's qualification run and tag, "since 0.5.0", or "added in
0.4.0" (`RELEASE_EVIDENCE_LINE_PATTERNS` in `scripts/release.py`). Those lines
change when the published release's evidence is promoted, not at the bump.
Write new evidence prose in one of those forms so the next bump keeps it.

The branch and pull request are created with the release GitHub App's
installation token, so the PR Gate starts on the PR by itself. (A pull
request opened with `GITHUB_TOKEN` starts no workflows: 0.4.0's needed a
dispatched copy of the gate and waited six hours for a run approval.) On a
pull request that changes the workspace version, the PR Gate's policy job
runs `scripts/release.py notes-final`, the same changelog and release-notes
finality check publication runs, so unfinished notes are found before
qualification rather than after it.

### Release App

The workflow needs a GitHub App installed on this repository, configured once
by a repository admin:

1. GitHub, **Settings → Developer settings → GitHub Apps → New GitHub App**
   (under the account that owns the repository). Name it, for example,
   `rvoip-release`. Homepage URL: the repository URL. Uncheck **Webhook →
   Active**.
2. **Repository permissions**: *Contents* Read and write, *Pull requests*
   Read and write. *Metadata* Read-only is added automatically. Nothing else.
3. **Where can this GitHub App be installed?** Only on this account. Create
   it.
4. On the App's page, note the **Client ID**, then **Generate a private key**
   (a `.pem` file downloads).
5. **Install App** → this account → **Only select repositories** →
   `rvoip`.
6. In the repository, **Settings → Secrets and variables → Actions**:
   add the variable `RVOIP_RELEASE_APP_CLIENT_ID` (the Client ID) and the
   secret `RVOIP_RELEASE_APP_PRIVATE_KEY` (the whole `.pem` file).
7. If a branch ruleset restricts who may push `release/**` branches or open
   pull requests, add the App to its bypass or actor list.

#### Without the App

The App is optional. When either setting is unset, Prepare warns ("Prepare
release PR fallback") and uses `GITHUB_TOKEN` to push the branch and open the
PR. GitHub then holds the PR's own `pull_request` PR Gate run until a
maintainer approves it, because a bot opened the PR, and the PR cannot merge
until that run passes; a dispatched copy of the gate does not count. Prepare
dispatches one anyway as an early signal, then writes the held run's link to
its job summary, a warning annotation and a comment on the PR. A maintainer
opens the link and clicks **Approve and run** (about 25 minutes of gate after
that). The workflow never approves runs itself, and no repository approval
setting changes.

The underlying `scripts/release.sh prepare` command rejects unstable SemVer
strings, version downgrades, versions already present on crates.io, dirty
trees, missing internal dependency versions, and a workspace inventory other
than the expected 50 publishable packages. It updates package inheritance and
the lockfile transactionally.

### Version references

Preparation rewrites the workspace version in the files listed in
`ACTIVE_RELEASE_METADATA_FILES` (`scripts/release.py`). Before and after the
rewrite it scans every Cargo manifest, Markdown file and Rust source outside
`target/`, `.git/` and `node_modules/` for rvoip dependency snippets, such as
`rvoip-sip = "X.Y.Z"`, a table with `version = "X.Y.Z"`, a key renamed with
`package = "rvoip-…"`, or the same lines inside doc comments. Every snippet must
name exactly the workspace version; a partial requirement like `"0.3"` fails
too. A file that carries such a snippet therefore belongs in the active list
so that preparation moves it. `CHANGELOG.md`, migration guides named for a
release (`MIGRATING_0.4.md`, `MIGRATION_0.3.5.md`), and the paths in
`HISTORICAL_RELEASE_METADATA_PREFIXES` keep the versions they were written
for.

### Changelog

Every release must describe itself in `CHANGELOG.md`. Add entries under
`## Unreleased` as changes land, or at the latest before running **Prepare
release PR**. Preparation moves those entries under a new
`## X.Y.Z — YYYY-MM-DD` heading in the release commit and refuses to run while
`## Unreleased` is empty. A hand-written `## X.Y.Z` section is accepted
instead, as long as `## Unreleased` is then empty. Subsection headings and
HTML comments alone do not count as entries.

Verification and publication enforce the same rule: they reject a release
whose `CHANGELOG.md` has no non-empty `## X.Y.Z` section. `CHANGELOG.md`,
`changes/**` and `docs/release/**` are release bookkeeping: they never enter a
gate's input digest, so finishing the changelog or the release notes after
qualification does not invalidate any evidence.

## Verify

After the preparation PR merges, run **Release qualification** for that exact
`main` commit. After release-orchestration changes merge, use
`remote-preflight` first. It launches the same 18-worker, 100-vCPU EC2 shape as
a full run, but
executes short infrastructure probes so role assumption, quota, instance
startup, OS limits, tool installation, repository checkout, S3 evidence
transfer, controller reconciliation, and cleanup fail within a target of 15
minutes.
The preflight is deliberately non-publishing and is not release evidence.

The release profiles include `security.codeql-exact`, which waits up to one
hour for all five CodeQL categories to bind to the exact candidate commit and
fails on any open alert. It is a gate in the hosted evidence shard, so the wait
overlaps every other gate instead of holding the planner, and an analysis of an
older main commit still counts after newer pushes. A main analysis of a commit
with the candidate's exact source tree also counts: a version-bump candidate
merged through a merge commit is analysed only as that merge commit. Release workflows also raise
rustup's bounded download retry count to tolerate transient distribution-network
resets without weakening any test or evidence requirement.

Use `remote-core` for a hosted-runner dry run and `remote-release` for the
complete nightly profile. The release profiles `release-patch` and
`release-minor` are both `remote-release` plus the release-only RFC 7502
confirmation gate `perf.rfc7502-release` (see
`docs/release/BENCH_GATE_INTERFACE.md`). Patch versions may instead explicitly
select `release-patch-smoke` as described above. `perf.rfc7502-minor` (profile
`bench-minor`) runs on demand. The candidate may be any commit on `main`, not only its
head, so a merge during qualification does not restart it. Do not start the full profile unless the exact
release machinery has a recent successful preflight. The first candidate
should set `first_candidate=true`; after a fix, provide the prior qualification
run and the previous candidate SHA, and set `first_candidate=false`, so exact
matching evidence can be reused while failed and affected gates are rerun.
A gate whose newest prior receipt failed reruns even when an older receipt
with the same inputs passed. The exception is `security.codeql-exact`
(`reuse_exact_pass_after_failure` in the catalog): its result is GitHub's
analysis of the inputs, so an exact-input PASS outlives a later run that could
not see those analyses.
Diagnose and reproduce a failed gate by itself before spending another complete
qualification run.

For a real EC2 performance, soak, or interoperability failure, dispatch
`remote-diagnostic` and enter one or more exact catalog gate IDs in
`diagnostic_gates`, separated by commas. A candidate on `main` may be
dispatched from `main`. A branch head must be dispatched from that branch
(`gh workflow run release-qualify.yml --ref <branch> -f candidate=<its head>`):
a run's caches are scoped to the ref it runs on, so code that is not on
`main` never saves a cache that `main`'s runs restore. The planner accepts only
executable EC2 or bench-lane gates from the release profiles, adds their
declared dependencies, and runs them fresh with their release commands,
machines, workloads, and thresholds. At most 20 gates may be requested. The
resulting profile is non-publishing and cannot qualify a release. A diagnostic
given `prior_run_id` and `first_candidate=false` may reuse earlier diagnostic
evidence, which is how receipt reuse across a version bump is demonstrated;
its own evidence is still never reusable for release.

The next complete qualification may combine up to five evidence runs by
entering their comma-separated IDs in `prior_run_id`. This lets it consume the
successful receipts from a failed full run plus corrected diagnostic runs,
while still rerunning anything failed, changed, stale, missing, or
digest-mismatched. Candidate inventory and final aggregate receipts are always
regenerated. Use `changed_since` for the previous candidate SHA after a code
fix; unknown mappings still invalidate the full profile.

The workflow produces a candidate-bound plan, per-gate receipts, one aggregate
qualification receipt, and a generated human-readable report bundle. A gate can be reused only when its source,
transitive workspace dependency closure, gate definition, toolchain/container,
resource class, and thresholds have identical SHA-256 inputs, and only from a
receipt whose candidate is the new candidate or one of its ancestors (the
receipt chain; the plan and the run summary list each link and the files
changed since it). Unknown changes fail closed to a full run. The aggregate is
signed as a release evidence artifact and is the only qualification input
accepted by protected publication.

Input digests are version-normalized (`input_normalization`
`rvoip-version-normalized-v1` in every plan). Cargo manifests hide the
workspace version and every requirement on an rvoip package; lockfiles hide
the versions of path packages, while registry and git packages keep their
versions and checksums; and the documents `release.py prepare` rewrites hide
their `X.Y.Z` tokens. A commit that only bumps the version therefore has its
parent's gate inputs: requalifying it with `first_candidate=false` and the
parent's run in `prior_run_id` reruns only the always-fresh bookkeeping gates
(source fingerprints, package inventory, the Jambonz upstream check and the
collector's reports), all on hosted runners. The collector stages each reused
gate's evidence beside the fresh evidence, so the performance reports render
from the reused results and the next run can reuse them again. Performance
gates are reused as a group from one prior run, because their results are
stored per worker; the canonical 2,000-CPS evaluation is bound to the ancestor
commit that measured it. The report renderer accepts such results only when
their commit is in the plan's receipt chain and is the commit the reused
performance receipts name, and the release report then names that commit
instead of claiming the rows were measured on the tested commit.

After collection, `scripts/release/render_qualification_reports.py` rejects any
missing, duplicate, stale, cross-candidate, unclean, or hash-mismatched receipt,
command log, or performance result. It emits the release, complete-gate, and
performance reports plus a machine summary and checksummed report attestation.
The bundle is uploaded inside `release-gate-evidence`; after a successful
release, commit its immutable dated copy and promote the same files into
`crates/sip/rvoip-sip/docs/`. Reporting does not rerun a gate or rewrite a
measurement. The artifact's GitHub SHA-256 digest and run URL must be supplied
when producing the committed derivation.

The release verifier also checks the catalog's 108-gate coverage ledger. It
rejects a publication aggregate while any legacy gate lacks a structured remote
replacement, even if the selected remote profile itself passes. This prevents
the migration from silently reducing release coverage; the existing beta
wrapper remains available for that compatibility work.

The local command remains available for diagnosis or emergency recovery, but
it is not the normal release authority:

```sh
scripts/release.sh audit
scripts/release.sh verify --version X.Y.Z \
  --remote-qualification /path/to/aggregate.json
```

Verification still validates the unified workspace metadata, exact 50-crate
package inventory, package file manifests, and registry-resolvable archive
hashes. Before first publication, Cargo cannot build a dependent `.crate`
archive until that crate's new internal dependency version is visible on
crates.io, so archive hashes are completed during the topological publication
run.

The `remote-core` profile uses GitHub-hosted runners. The complete
`remote-release` profile sends performance, soak, and PBX/SIPp gates to real
ephemeral EC2 workers in a dedicated release VPC. One GitHub controller
assumes the provisioner role through GitHub OIDC role assumption, creates all
planned workers concurrently, monitors their immutable S3 results, verifies
and merges their evidence, and terminates every instance together with its
delete-on-termination root volume. A separate cleanup job sweeps interrupted
runs, and a scheduled janitor terminates any worker that outlives its
expiry tag. The workers never receive the crates.io token, no cloud access
key is stored in GitHub, and no release worker remains provisioned between
qualifications. [docs/AWS_RELEASE_WORKERS.md](AWS_RELEASE_WORKERS.md)
records the machine classes, account resources, worker contract, and
evidence layout.

Hosted qualification, release preparation, and publication runners install the
native ALSA, Opus, OpenSSL, libvpx, and Protobuf development packages before
building. `libvpx-dev` is required by the WebRTC VP8/VP9 dependency graph when
the release rustdoc gate compiles the complete workspace with `--all-features`.

The current full profile is balanced across six `m5.4xlarge` short-performance
workers, three `m5.4xlarge` long-soak workers, seven `m5.xlarge`
burst/soak workers, one `m5.4xlarge` stateful interoperability worker, and
two `m5.large` proxy-interoperability workers. Each proxy worker runs six
of the twelve required peer/order/transport rows. Workers that drive
2,000 CPS get 16 vCPUs so the gates measure the code rather than CPU
saturation; the total runtime shape is 192 concurrent On-Demand vCPUs,
checked against the account's vCPU quota before any instance is created. These are real
performance machines; the workflow
does not substitute GitHub-hosted capacity or reduce workloads and thresholds.
Before creating that runtime shape, the controller uses one ephemeral
`m5.8xlarge` builder with a gp3 root volume to compile the selected
performance executables exactly once. The builder uploads a candidate-, source
tree-, toolchain-, and environment-bound bundle to S3, then is terminated
before the measurement workers start. Every performance worker verifies the bundle and
each executable by SHA-256 and records both bundle and manifest digests in its
gate receipt. Compilation therefore cannot perturb performance measurements or
be repeated independently on every worker.
The canonical 2,000-CPS driver also pins each of its four Alice endpoint
shards to 16 app-session event dispatcher workers. That preserves the reviewed
configuration on the standardized eight-vCPU worker instead of allowing the
library's host-CPU-derived endpoint default to change the experiment.
The `remote-preflight` profile recreates that complete capacity shape, including
all 18 concurrent instance creations, but its short probes never substitute for the
real performance, interoperability, and soak commands in `remote-release`.
The two-hour split soak (`perf.soak-candidate`, 7,200 s from 0.5) establishes a
physical lower bound of two hours for a fresh qualification, plus short provisioning and evidence overhead. The shared build
stage is intentionally outside the measured workloads. Its finished bundle is
reused across workflow reruns only when the exact candidate SHA, release
environment, and selected performance gate set produce the same cache key. A
hit avoids the approximately full-LTO build delay without shortening or
dividing the continuous soak requirement. Any missing object or cache-key,
manifest, bundle, or executable digest mismatch fails closed. Gates
whose exact source, dependency, definition, environment, and threshold digests
remain unchanged may reuse successful prior evidence on a later candidate.
The canonical 2,000-CPS release evaluation is an explicit exception: it is
always fresh and runs three clean passes from the exact candidate. The release
report also requires a current performance evaluation in JSON and Markdown and
a SHA-256 index covering the packaged performance artifacts. July 2026 results
remain historical baselines and cannot qualify a later release.
The regression audit still reports every latency comparison, but a current
latency below 10 ms cannot fail the percentage regression gate. At 10 ms or
above, the existing 25% latency tolerance applies. Throughput, memory, ASR,
and NER thresholds are unchanged.
The S3 evidence bucket lifecycle expires only `release-cache/` objects after 14
days; it does not apply to the durable run-scoped qualification receipts and
logs.
Each proxy row has its own stable gate ID, so a later diagnostic can rerun only
the failed combination without rerunning the other eleven rows.

The shared builder and EC2 workers use a verified, pinned `sccache` binary
with a private S3 bucket as its lifecycle-managed compiler cache, reached
through the runner instance role rather than a stored key. The cache is
content-addressed, contains no release credentials, and is shared only by
trusted protected-main or same-repository diagnostic workflows. Build
processes record cache statistics in their evidence. A cache download or
backend failure falls back to direct compilation without changing the
command, workload, machine class, or acceptance threshold. Hosted release
checks are balanced across twelve standard shards; together with five nightly
shards, one evidence shard, and the one EC2 controller, the workflow remains
below the repository's twenty-job concurrency ceiling.

This verification is the version/package delta boundary. It does not claim
that a prior beta run exercised a later version-only commit.

### Approved beta carry-forward verification

For the owner-approved `0.3.4` release, verification may consume the dedicated
carry-forward attestation instead of a newly completed full beta report:

```sh
scripts/release.sh verify --version 0.3.4 \
  --beta-carry-forward-attestation \
  /path/to/0.3.4/carry-forward-attestation.json
```

The `rvoip-release-carry-forward-attestation-v1` verifier is limited to
`0.3.4`. It requires a clean exact release commit and source fingerprint,
`v0.3.3` as the delta base, the unchanged SHA-256-bound `0.3.2` exception, and
one fresh canonical 2,000-CPS/65,000-call real-media PASS. The canonical
evidence is copied in full and hash-manifested; its persisted acceptance,
performance audit, cleanup convergence, source binding, executable hash, and
evidence-tree hash are independently rechecked.

This mode still runs the normal current workspace compile, library, target,
integration, example, doctest, and 46-package verification. Its receipt says
`OWNER-APPROVED-CARRY-FORWARD` and `NOT-RERUN`; it cannot label the inherited
`0.3.2` evidence as a current beta PASS. The `0.3.4` full beta,
interoperability matrix, and long soaks remain explicitly `NOT-RERUN`.

### Approved targeted-delta verification

For an owner-approved, narrowly scoped vCon patch, verification can consume a
commit-bound targeted-delta attestation instead of rerunning the full SIP beta
suite and broad workspace test/doc suites:

```sh
scripts/release.sh verify --version X.Y.Z \
  --targeted-delta-attestation /path/to/targeted-delta.json
```

This mode still validates the unified workspace manifest, runs
`cargo check --workspace --all-targets --locked`, and produces every package
file manifest and every registry-resolvable archive hash. It then reruns this
fixed targeted matrix:

- `vcon-all-targets`: `cargo test -p rvoip-vcon --all-targets --locked`
- `core-vcon-lib`: `cargo test -p rvoip-core --lib vcon --locked`
- `core-vcon-emission`: `cargo test -p rvoip-core --test vcon_emission --locked`
- `core-no-default-features`: `cargo check -p rvoip-core --no-default-features --all-targets --locked`
- `core-all-features`: `cargo check -p rvoip-core --all-features --all-targets --locked`
- `quic-e2e-full-stack`: `cargo test -p rvoip-quic --test e2e_full_stack --locked`
- `facade-voip-3`: `cargo check -p rvoip --features voip-3 --locked`
- `ai-harness-example`: `cargo check --manifest-path examples/11-ai-harness-demo/Cargo.toml`
- `release-unit-tests`: `python3 -m unittest scripts/test_release.py`

The live
`cargo test -p rvoip-vcon-postgres --all-targets --features core-store,live-tests --locked`
result (`postgres-core-store-live`) is not rerun by this command. It must
instead be supplied as hash-bound JSON evidence with
schema `rvoip-vcon-postgres-live-evidence-v1`, the exact release commit, the
exact approved Cargo argv, exit status `0`, `live_database: true`, a PostgreSQL
server version, `ephemeral_database: true`, an environment object containing
the provider, image, database name, and unique run identifier (never
credentials), and a timezone-aware `recorded_at`.

The attestation schema is `rvoip-targeted-delta-attestation-v1`. It must bind
the exact release version and commit, the vCon schema commit
`2342aba64bdb71d9e80ab6e274a3921e2b1c769e`, an existing ancestor base commit,
the exact changed-path list, all named commands with their exact argv/commit
and exit status `0`, the live PostgreSQL evidence path and SHA-256, and
timezone-aware owner approval metadata. For 0.3.3, the base commit must resolve
exactly from the immutable `v0.3.2` tag; a later arbitrary ancestor cannot hide
out-of-scope changes. The release tool checks the declared
path list against the Git diff and against its hard-coded vCon-only policy;
self-declaring an unrelated SIP, media, or workspace path does not authorize
it. The resulting receipt copies the ephemeral PostgreSQL environment so the
targeted qualification cannot be mistaken for a test against an unspecified
or persistent database.

The verification inputs `--beta-report-root`, `--beta-exception-attestation`,
`--beta-carry-forward-attestation`, `--targeted-delta-attestation`, and
`--remote-qualification` are mutually exclusive. A targeted receipt says
`NOT-RERUN` for the beta, broad workspace tests, and doctests; it never
relabels them as passing. Receipt schema v4 records the attestation hash,
targeted commands, PostgreSQL evidence hash, and the manifest/compile/package
checks that did run.

## Publish

Use the protected **Publish protected release** workflow and provide the
successful release-profile qualification run ID. One dispatch needs one
approval. Its `package` job runs without the protected environment: it
verifies the qualified commit, checks the release notes are final, and runs
one `cargo package` over every publishable crate, which assembles each
archive against Cargo's local registry overlay before any of them is on
crates.io. Building every crate from its archive takes about 30 minutes on 16
vCPUs, so that is the `package.archives` qualification gate
(`release.py package-check`): it runs on the nightly candidate and the
version-bump commit reuses it. The archives, their SHA-256 (`SHA256SUMS`) and
the topological publication plan are uploaded as the `release-packages`
artifact. With `execute=false`
the run stops there; that is the dry run.

With `execute=true` the `publish` job then waits for the `release-publish`
approval and publishes exactly those archives: it neither verifies nor
compiles again. Packaging is deterministic, so each crate is re-packaged
immediately before upload and must reproduce the dry run's bytes, or nothing
is uploaded; after upload, crates.io's checksum must equal the same SHA-256.
Crates are uploaded one topological level at a time, up to four at once
(`--jobs`), and an upload that crates.io rate-limits (HTTP 429) backs off and
retries. (Packaging all 46 `v0.4.0` crates this way reproduced crates.io's
recorded checksums for every one.)

The underlying commands:

```sh
scripts/release.sh package --version X.Y.Z --output target/release-packages
scripts/release.sh publish --version X.Y.Z --packages target/release-packages --execute
```

The workflow resolves and verifies the signed aggregate before trusting its
candidate SHA. The candidate must be the current `main` commit or an ancestor
of it, and the aggregate must bind that exact commit and its gate catalog. The
workflow then checks out the qualified product commit on its local `main`
branch and runs the complete topological package preflight with reviewed
release tooling captured from the protected workflow revision. This allows a
publishing-only workflow fix without relabeling a newer product commit as
qualified. The crates.io token exists only in the approval-protected
`release-publish` environment and is never available to PR, nightly, or
performance runners.

Publication normally requires a clean `main` equal to `origin/main`. The
protected workflow may instead supply the exact signed qualification SHA; in
that mode the clean local `main` must equal that full SHA and it must be an
ancestor of live `origin/main`. Both modes require the matching verification
receipt and an unused `vX.Y.Z` tag. Each archive's file manifest must match
the verified receipt. The tool waits for every version in a level to become
visible on crates.io, with the dry run's checksum, before it publishes the
next level.

An interrupted run is resumable. A version already on crates.io is skipped
only when its registry checksum matches the locally verified `.crate` artifact;
any mismatch fails closed.

After all 50 versions are visible, the workflow creates the protected
annotated tag and GitHub release with generated notes listing merged PRs by
release-note label. It refuses to tag or release a partial crates.io
publication. An interrupted publication is resumable; an existing version is
skipped only when its registry checksum matches the locally verified archive.

### Publishing a crate for the first time

The publish workflow creates a new crate the same way it uploads a new version,
so there is no separate manual step. Before approving a release that adds one,
the maintainer checks:

- The crates.io token behind the `release-publish` environment's
  `CARGO_REGISTRY_TOKEN` secret has the `publish-new` scope as well as
  `publish-update` (a token created without scopes has both). With only
  `publish-update`, the new crate's upload is refused after earlier levels are
  already public.
- If the token is limited to crate name patterns, one of them matches the new
  name, and the token does not expire before the release.
- The name is still free: `scripts/release.sh audit` shows `UNPUBLISHED`.

The token's account becomes the only owner of the new crate. Add any other
owners with `cargo owner --add` afterwards.

A dev-dependency on a workspace crate that publishes later must be path-only,
without a version, so that packaging drops it. A versioned one is a publish
cycle, and `release.py` rejects it.

## Deprecated Entrypoints

- `scripts/bump_version.sh X.Y.Z` forwards to unified preparation.
- `scripts/publish_train.sh --audit` forwards to unified audit.
- Alpha/beta `--train` publication fails closed. Split release trains are no
  longer supported.
