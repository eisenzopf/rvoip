// Shared application-profile wire vectors, also run against the Rust
// coordinator by crates/uctp/rvoip-uctp/tests/application_profile_vectors.rs.
// Here the test plays the server side of each transcript and checks how the
// client negotiates, stamps payload.profile and surfaces every reply.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { UctpClient, UctpError, envelope } from '../client.mjs';

const dir = new URL('../../../crates/uctp/rvoip-uctp/tests/vectors/application_profile/', import.meta.url);
const vectors = readdirSync(dir).filter(name => name.endsWith('.json')).sort()
  .map(name => JSON.parse(readFileSync(new URL(name, dir), 'utf8')));

function server(advertisement) {
  return class Socket extends EventTarget {
    static instances = [];
    constructor() {
      super(); this.readyState = 0; this.sent = [];
      this.constructor.instances.push(this);
      queueMicrotask(() => { this.readyState = 1; this.dispatchEvent(new Event('open')); });
    }
    send(serialized) {
      const request = JSON.parse(serialized); this.sent.push(request);
      if (request.type === 'auth.hello') queueMicrotask(() => this.emit(envelope('auth.challenge', {
        nonce: 'n', accepted_methods: ['bearer'], server_capabilities: { ...(advertisement ?? {}) },
      }, { in_reply_to: request.id })));
      if (request.type === 'auth.response') queueMicrotask(() => this.emit(envelope('auth.session', {
        identity_id: 'participant',
      }, { in_reply_to: request.id })));
    }
    emit(frame) { this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(frame) })); }
    close() { if (this.readyState !== 3) { this.readyState = 3; this.dispatchEvent(new Event('close')); } }
  };
}

test('vector files are present', () => assert.equal(vectors.length, 16));

for (const vector of vectors) {
  test(`application profile vector ${vector.name}`, async t => {
    const profile = vector.server.handler?.profile;
    const advertised = vector.advertisement?.application_profiles ?? [];

    if (!advertised.length) {
      // A client that needs a profile refuses before sending its credential.
      const Socket = server(vector.advertisement);
      const strict = new UctpClient('ws://localhost:1', 'BEARER_CANARY', {
        WebSocketImpl: Socket, applicationProfile: 'example/control-v1',
      });
      await assert.rejects(strict.connect(), /advertise/);
      assert.deepEqual(Socket.instances[0].sent.map(frame => frame.type), ['auth.hello']);
    }

    const Socket = server(vector.advertisement);
    const client = new UctpClient('ws://localhost:1', 'token', {
      WebSocketImpl: Socket, ...(advertised.includes(profile) ? { applicationProfile: profile } : {}),
    });
    t.after(() => client.close());
    const unanswered = [];
    for (const step of vector.steps) {
      const request = step.send;
      if (step.phase === 'before_auth') {
        // The client itself never sends application commands unauthenticated.
        await assert.rejects(client.request(request), /Authenticate/);
        continue;
      }
      if (!client.authenticated) {
        await client.connect();
        const hello = Socket.instances[0].sent[0];
        assert.deepEqual(hello.payload.capabilities,
          client.applicationProfile ? { application_profiles: [profile] } : {});
      }
      if (step.compare_with_profile_removed) continue; // server-side rule only
      if (client.applicationProfile && request.payload.profile === client.applicationProfile) {
        // command() stamps exactly the opt-in field the vector carries.
        const { profile: _omit, ...plain } = request.payload;
        const { cid, sid, connid } = request;
        assert.deepEqual(client.command(request.type, plain, { cid, sid, connid }).payload, request.payload);
      }
      const socket = Socket.instances.at(-1);
      const pending = client.request(request);
      assert.deepEqual(socket.sent.at(-1), request);
      if (!step.expect) { unanswered.push(pending); continue; }
      // The exact reply envelope the Rust coordinator produces for this step.
      socket.emit(step.expect);
      if (step.expect.type === 'error') {
        await assert.rejects(pending, error => {
          assert.ok(error instanceof UctpError);
          assert.equal(error.requestId, request.id);
          assert.equal(error.code, step.expect.payload.code);
          assert.equal(error.outcomeUnknown, false);
          assert.deepEqual(error.response, step.expect);
          return true;
        });
      } else {
        assert.deepEqual(await pending, step.expect);
      }
    }
    client.close();
    // Commands still in flight when the connection ends have an unknown outcome.
    for (const pending of unanswered) {
      await assert.rejects(pending, error => error.outcomeUnknown === true);
    }
  });
}
