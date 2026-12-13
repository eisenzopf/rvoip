// Wire vectors for the standard profile conversation-control/1
// (CONVERSATION_PROTOCOL.md §18), shared with
// crates/uctp/rvoip-uctp/tests/conversation_control_vectors.rs.
// The test plays the server: it advertises the profile, receives each request
// from the real client and answers with the vector's reply or error.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { UctpClient, UctpError, envelope } from '../client.mjs';

const PROFILE = 'conversation-control/1';
const dir = new URL('../../../crates/uctp/rvoip-uctp/tests/vectors/conversation_control/', import.meta.url);
const vectors = readdirSync(dir).filter(name => name.endsWith('.json')).sort()
  .map(name => JSON.parse(readFileSync(new URL(name, dir), 'utf8')));

class Server extends EventTarget {
  static last;
  constructor() {
    super(); this.readyState = 0; this.sent = []; Server.last = this;
    queueMicrotask(() => { this.readyState = 1; this.dispatchEvent(new Event('open')); });
  }
  send(serialized) {
    const request = JSON.parse(serialized); this.sent.push(request);
    const answer = (type, payload) => queueMicrotask(() => this.emit(envelope(type, payload, { in_reply_to: request.id })));
    if (request.type === 'auth.hello') {
      answer('auth.challenge', { accepted_methods: ['bearer'], server_capabilities: { application_profiles: [PROFILE] } });
    }
    if (request.type === 'auth.response') answer('auth.session', { identity_id: 'part_owner' });
  }
  emit(frame) { this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(frame) })); }
  close() { this.readyState = 3; }
}

async function connected(t) {
  const client = new UctpClient('ws://localhost:1', 'token', { WebSocketImpl: Server, applicationProfile: PROFILE });
  t.after(() => client.close());
  await client.connect();
  assert.deepEqual(Server.last.sent[0].payload.capabilities, { application_profiles: [PROFILE] });
  return client;
}

test('conversation-control vector files are present', () => assert.equal(vectors.length, 42));

for (const vector of vectors) {
  test(`conversation-control vector ${vector.name}`, async t => {
    const client = await connected(t);
    if (vector.push) {
      const seen = [];
      client.onEvent(frame => seen.push(frame));
      Server.last.emit(vector.push);
      assert.deepEqual(seen, [vector.push]);
      assert.equal(seen[0].payload.profile, PROFILE);
      return;
    }
    const { request, outcome } = vector;
    // command() stamps exactly the profile the vector carries.
    const { profile, ...payload } = request.payload;
    assert.equal(profile, PROFILE);
    const ids = Object.fromEntries(['cid', 'sid', 'connid'].filter(key => key in request).map(key => [key, request[key]]));
    const built = client.command(request.type, payload, ids);
    assert.deepEqual({ ...built, id: request.id, ts: request.ts }, request);

    const pending = client.request(request);
    assert.deepEqual(Server.last.sent.at(-1), request);
    if (outcome.reply) {
      Server.last.emit(outcome.reply);
      const reply = await pending;
      assert.deepEqual(reply, outcome.reply);
      assert.equal(reply.payload.profile, PROFILE);
    } else {
      Server.last.emit(envelope('error', { code: outcome.error.code, category: 'application', reason: outcome.error.reason },
        { in_reply_to: request.id }));
      await assert.rejects(pending, error => error instanceof UctpError
        && error.code === outcome.error.code
        && error.response.payload.reason === outcome.error.reason
        && error.outcomeUnknown === false);
    }
  });
}
