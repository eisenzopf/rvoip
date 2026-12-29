# Stronger types and robustness in `rvoip-sip-core`

Status: proposal for review. This document changes no code. Every statement
about today's code was checked by reading `main` at `7dbbb9b86` (v0.6.2 plus two
fixes); paths are relative to `crates/sip/sip-core/` unless they start with
another folder.

## Summary

The question was whether the SIP library should get stronger types. The answer
after reading the code is: a little, in one place, and most of the gain comes
from three cheaper steps that are not types at all.

| # | Step | What `main` has today | Public API |
|---|------|-----------------------|------------|
| 1 | Read typed parameters through typed accessors | Most typed accessors exist; three callers still go through text | one small break (1d) |
| 2 | Make a leak fail the build | 8 `Box::leak` calls, no lint | none |
| 3 | Make "parse, write, parse again" a tested property | Not tested; fails in Strict mode within a second of fuzzing | none |
| 4 | Fuzz every night for minutes, not 1,000 runs at a release | 14 targets; 1,000 runs each, only in full release qualification | none |
| 5 | Leave the header enum and message types alone | | none |

## 1. Typed accessors for typed parameters

### Today

`Param` already stores these values typed (`src/types/param.rs:248-279`):
`Expires(u32)`, `Received(IpAddr)`, `Ttl(u8)`, `Q(NotNan<f32>)`,
`Duration(u32)`, `Rport(Option<u16>)`.

Typed accessors that exist:

| Type | Accessors | Where |
|------|-----------|-------|
| `Address` | `expires() -> Option<u32>`, `q() -> Option<NotNan<f32>>` | `src/types/address.rs:465`, `:536` |
| `Via` | `received() -> Option<IpAddr>`, `ttl() -> Option<u8>`, `rport() -> Option<Option<u16>>` | `src/types/via.rs:519`, `:653`, `:722` |
| `ViaHeader` | `received() -> Option<String>`, `ttl() -> Option<u8>` | `src/types/via.rs:1148`, `:1156` |
| `Contact` | `expires()`, `q()` | `src/types/contact.rs:388`, `:460` |
| `RetryAfter` | field `duration: Option<u32>` | `src/types/retry_after.rs:117` |
| `MediaDescription` | `get_ptime() -> Option<u32>` | `src/types/sdp.rs:1610` |

Text accessors, with four different return types:

| Function | Returns | Where |
|----------|---------|-------|
| `Address::get_param` and its wrappers on `ReplyTo`, `ReferredBy`, `ReferTo` | `Option<Option<&str>>` | `address.rs:673`, `reply_to.rs:252`, `referred_by.rs:274`, `refer_to.rs:309` |
| `AlertInfo::get_param`, `RetryAfter::get_param` | `Option<&str>` | `alert_info.rs:192`, `retry_after.rs:345` |
| `SessionExpires::get_param`, `Via::get`, `ViaHeader::param_value` | `Option<Option<String>>` | `session_expires.rs:135`, `via.rs:300`, `via.rs:1266` |
| `MediaDescription::get_generic_attribute_value` | `Option<Option<&str>>` | `sdp.rs:1703` |

`Address::get_param` must return `&str` for a value that is stored as a number,
so it formats the number and leaks the string: six `Box::leak` calls
(`address.rs:678-707`). `get_generic_attribute_value("ptime")` does the same
(`sdp.rs:1710`).

Only three callers in the workspace ask a text accessor for a typed key, and all
three parse the text straight back into the number:

- `Contact::expires` (`src/types/contact.rs:390`) and `Contact::q` (`:462`);
- `accepted_registration_expires` in
  `crates/sip/rvoip-sip/src/adapters/dialog_adapter.rs:2254`, once per Contact
  address of every answer to a REGISTER.

Nothing in the workspace calls `get_generic_attribute_value` outside `sdp.rs`.

### Proposed

a. Switch the three callers to `Address::expires()` and `Address::q()`. No
   signature changes. This removes the number-to-text-to-number round trip from
   the registration path.

b. Add one borrowing accessor, `Address::param(&self, name: &str) -> Option<&Param>`.
   It gives a caller the typed value of any parameter without allocating. I
   would not add `received()`, `ttl()`, `rport()` and `duration()` to `Address`:
   those are Via and Retry-After parameters, they already have typed accessors
   where they belong, and nothing reads them from an `Address`.

c. Keep `get_param` as the text view of any parameter, and say in its
   documentation that typed keys have typed accessors. I recommend against
   making `get_param("expires")` answer `None` ("unknown parameters only"): it
   would compile unchanged and silently change behaviour for outside callers.

d. Make `ViaHeader::received` return `Option<IpAddr>`, as `Via::received` does.
   This is the one breaking change of this section. In the workspace only
   tests read it (`src/parser/mod.rs:299` and the torture tests); `sip-dialog`
   already reads the `IpAddr` from `Via::received`.

### Relation to the `Cow` change

The `Cow` change (the second half of the header parser memory fix, in review
separately) makes `get_param` and `get_generic_attribute_value` return
`Cow<str>`: borrowed for text parameters, owned for numeric ones. It stops the
leak and is needed whatever is decided here, because `get_param` stays public.
Steps a to c make the typed path the one rvoip itself uses, so the owned branch
of the `Cow` is only taken by outside callers who ask for text. No second
signature change follows from this proposal.

## 2. Make leaks impossible

### Today

Every `Box::leak` in `src/` (there is no `mem::forget`, `.leak()` or
`ManuallyDrop` in the crate):

| Where | What is leaked |
|-------|----------------|
| `src/parser/headers/www_authenticate.rs:53` | the unfolded copy of a folded header value (fixed by #733) |
| `src/types/address.rs:678`, `:681`, `:685`, `:689`, `:704`, `:707` | the text of `expires`, `received`, `ttl`, `q`, `duration`, `rport` |
| `src/types/sdp.rs:1710` | the text of `ptime` |

Elsewhere in the workspace's library code there is one `mem::forget`
(`crates/media/rtp-core/src/executor.rs:3858`), and two uses in `rvoip-uctp`
tests.

### Proposed

- Clippy has a lint for `mem::forget` (`clippy::mem_forget`) but none for
  `Box::leak`. Use `disallowed-methods` in the root `clippy.toml` instead, for
  `Box::leak`, `Vec::leak`, `String::leak` and `std::mem::forget`, and set
  `disallowed_methods = "deny"` under `[workspace.lints.clippy]`. The explicit
  line is needed because the workspace allows the `style` group that this lint
  belongs to (`Cargo.toml:169`). The three existing uses outside `sip-core` get
  an `#[allow]` with a reason.
- No new CI job: the PR gate already runs `cargo clippy --all-targets`
  (`scripts/ci/run_checks.py:361`).
- Write the rule into `DEVELOPER_GUIDE.md`: a parser returns owned values or
  borrows from its input, never from a copy it made. A parser that has to
  rewrite its input first (unfolding) parses the copy inside the call and
  returns owned values, as #733 does. And a parser does not panic on any input.

## 3. One strictness, and a message that can be written back

### Today

`ParseMode { Strict, Lenient }` (`src/parser/message.rs:56`); `parse_message`
uses Lenient (`:268`). On `main`, Lenient is already narrow and written down
(`:35-54`): it accepts only what RFC 4475 and RFC 5118 let a liberal element
accept, and each repair yields a value that parses, "so they are never
forwarded" (`recover_header`, `:443-497`). A header that transaction processing
needs must parse in both modes (`is_essential`, `:415-430`).

Outbound, the transports call `validate_typed_outbound_message`
(`src/validation/wire.rs:491`) before they send, and `sip-dialog` calls
`validate_wire_request` / `validate_wire_response` (`:566`, `:656`) on what it
builds. A strict serialize-and-parse check exists
(`src/validation/generated.rs:24`), behind the `generated-validation` feature,
for messages rvoip builds itself.

There are three strictness switches, not one: `ParseMode`, `SdpParseMode`
(`src/sdp/parser/sdp_parser.rs:80`), and the cargo feature `lenient_parsing`
(`Cargo.toml:28`), which at compile time lets `src/parser/uri/absolute.rs:127-167`
accept any URI scheme verbatim. A cargo feature is switched on for the whole
build as soon as one crate asks for it.

### What was found

- The input that started this (a 180 with a malformed `From` and junk lines,
  found on a September copy of rvoip) is refused by `main` in both modes. The
  narrowing since then already closed it.
- The property itself does not hold on `main`. A fuzz target that parses,
  writes with `to_bytes()` and parses again failed after 2,387 runs, in under a
  second, from five valid seed messages. Reduced: `To: Bviacsip:bob@biloxi.example.com>;tag=a5c85cf`
  is accepted, **also in Strict mode**, and is written as
  `To: <Bviacsip:bob@biloxi.example.com>>;tag=a5c85cf`, which neither mode
  parses. The transports' check, `validate_typed_outbound_message`, accepts
  that message. (`validate_wire_response` refuses it, but the fuzzed message
  also has no CSeq, so that says nothing about the `To`.)

So the fault is not what Lenient lets in. It is that nothing tests that an
accepted message can be written back.

### Options

A. Lenient stays narrow by construction: one `Message` type, and "accepted
   implies it can be written and parsed again" becomes a property that a fuzz
   target and a regression test per finding enforce.

B. A distinct `LenientMessage` type that cannot be sent without validation.

### Recommendation: A

- The failing case is accepted by Strict, so a type that marks lenient results
  would not have caught it.
- What a relay needs is that the writer never produces what the parser
  refuses. A marker type does not give that; the tested property does.
- B changes the return type of `parse_message`, which has about 220 call sites
  outside `sip-core`, tests included.

Concretely: add the `sip_roundtrip` target with seed messages to
`crates/sip/fuzz`, fix what it finds (first: a `To`/`From` addr-spec that
contains `>`), and replace the `lenient_parsing` cargo feature by `ParseMode`
so that SIP has one switch, chosen at run time by the caller.

## 4. Run the fuzz targets in CI for minutes

### Today

14 targets: `sip_message`, `uri`, `header`, `sdp` in `crates/sip/fuzz`, ten in
`crates/media/fuzz`.

- PR gate and main CI: `cargo fuzz check` only, which builds the targets and
  runs nothing (`scripts/ci/run_checks.py:649-676`, gate `release-tooling`).
- Full release qualification: each target with `-runs=1000 -max_total_time=10`
  (`scripts/release/build_gate_catalog.py:361-405`). `rtp_media_frame` has no
  gate. The shorter `release-patch-smoke` path runs no fuzzing
  (`docs/RELEASING.md:21-22`).
- No corpus or seed is kept in the repository.

Measured on a 4-core cloud machine on `main`: the `header` target builds in 50
seconds and does about 52,000 runs a second. 1,000 runs are therefore 20
milliseconds of fuzzing from an empty corpus, which does not get past the first
syntax check. The WWW-Authenticate leak (#733) was found by this same target in
under 90 seconds, on a September copy of rvoip.

### Proposed

- A scheduled nightly workflow, not a PR gate: every target for 180 seconds,
  one matrix job per target, with the corpus kept between runs in the Actions
  cache. That is 15 jobs of about five minutes each on GitHub-hosted runners,
  which cost nothing for a public repository.
- A few valid seed messages per SIP target in the repository, so a run starts
  behind the syntax check.
- On a finding the job fails and uploads the input as an artifact. It does not
  open an issue: a finding may be a vulnerability, and `SECURITY.md` asks for
  those privately.
- Change the release gates from `-runs=1000` to a time budget (60 seconds), and
  add the missing gate for `rtp_media_frame`.
- The workflow should land green: what the targets find today is fixed first,
  each finding in an ordinary pull request or privately, as it requires. #732
  (pinning the fuzz nightly) comes first.

## 5. What to leave alone

- **`TypedHeader`** (`src/types/headers/typed_header.rs`, about 60 variants):
  used about 2,250 times in 260 files. It is already the strong type. Changing
  its shape touches every caller for no safety gain.
- **`Message`, `Request`, `Response`**: same reasoning, see option B above.
- **`Param`**: already typed. The problem was reading it through text, not its
  shape.
- **`NotNan<f32>` for q**: a `QValue` newtype with the 0 to 1 range would be
  nicer, but setters already clamp (`address.rs:578`) and no fault came from it.
- **The text accessors' four return types**: untidy, but unifying them breaks
  every caller and removes no fault once the leaks are gone.

## 6. Suggested order of pull requests

Smallest first. Each names the test that proves it.

| # | Pull request | Proof | Breaking |
|---|--------------|-------|----------|
| 0 | In review already: #733 and the `Cow` change | their own memory-count tests | `Cow`: yes |
| 1 | `Contact::expires`, `Contact::q` and `accepted_registration_expires` read `Address::expires()` / `q()` (1a) | a memory-count test in the style of #733's `tests/header_parser_memory.rs` over 2,000 calls; fails before on `main` | no |
| 2 | `disallowed-methods` lint and the parser rule in `DEVELOPER_GUIDE.md` (2). After 0, so that no `Box::leak` is left in `sip-core` | the Clippy gate fails on a commit that adds a `Box::leak`; shown once in the pull request text | no |
| 3 | Fixes for what the existing targets and `sip_roundtrip` find today, one fault per pull request | the found input as a regression test, failing before | no |
| 4 | `sip_roundtrip` target, seeds, nightly fuzz workflow, time-based release gates (3, 4) | the workflow run on the pull request's branch is green; run by hand on the parent of #733 it finds the leak | no |
| 5 | `Address::param`, `get_param` documentation, `ViaHeader::received -> Option<IpAddr>` (1b to 1d) | doc tests; the two test files that read `ViaHeader::received` compare addresses instead of text | yes (1d) |
| 6 | `lenient_parsing` feature replaced by `ParseMode` (3) | the RFC 4475 torture tests pass without the feature | feature removed |
