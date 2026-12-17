# 11-ai-harness-demo

A voice agent on a live rvoip call. The agent answers for a parcel service, and
in one short call it:

- greets the caller and remembers the order number for the rest of the call;
- looks the order up with a tool while it says "One moment while I look up order
  4417";
- is interrupted in the middle of its answer, and notes how much the caller
  heard;
- asks for a keypress, and moves the delivery when the caller presses 1.

You need no account, key, microphone or network. The caller follows a script,
the speech providers are scripted, and the call comes from `rvoip-testkit`. All
else is real: `Orchestrator::attach_ai` runs the agent, its tools and its audio
as it would on a phone call.

## Run it

```bash
cargo run
```

It takes about four seconds, prints what happens as it happens, and then checks
it. The last lines are:

```text
ok   the agent greeted the caller first
ok   the tool started while the agent was still speaking
ok   the caller cut off one reply, part of which was heard
ok   the agent's history says which reply was cut off
ok   the agent remembered the order number
ok   the key moved the delivery
ok   rvoip reported both tool calls and the agent's Participant
ok   the agent ended the conversation, and was closed once
PASS: the agent handled the whole call
```

If a check fails, the program exits with a non-zero status. `cargo test` runs
the same check.

## Read it

| File | What it is |
|---|---|
| [`src/agent.rs`](src/agent.rs) | The agent and its tools: what you write |
| [`src/speech.rs`](src/speech.rs) | Scripted ASR and TTS: replace them with real providers |
| [`src/main.rs`](src/main.rs) | Sets up the call, plays the caller, and checks the result |
| [`src/trace.rs`](src/trace.rs) | The list of what happened |

At the end the conversation and the recording's length go into a vCon, the
standard record of a conversation.

## Make it yours

1. Implement `AsrProvider`, `AsrStream`, `TtsProvider` and `TtsPlayback` for your
   speech services.
2. Ask your language model in `DialogSession::turn`, and turn what it answers
   into a `DialogAction`. When it wants a tool, return `DialogAction::CallTools`.
3. Register a real transport with the `Orchestrator`, and call `attach_ai` with
   the `ConnectionId` of each answered call.
   [Example 14](../14-vapi-agent/) accepts SIP and WebRTC callers.

See the [harness guide](../../crates/extensions/rvoip-harness/README.md) for
time limits, partial results and agents that handle audio themselves, and
[Migrating to 0.6](../../docs/MIGRATING_0.6.md) if you have an agent written for
0.5.
