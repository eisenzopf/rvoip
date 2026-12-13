// Wire vectors for server-initiated renegotiation and connection.update
// action subscriber-track (CONVERSATION_PROTOCOL.md §7.7), shared with
// crates/uctp/rvoip-uctp/tests/subscriber_track_vectors.rs.
import test from 'node:test';
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { UctpClient, envelope } from '../client.mjs';

const dir = new URL('../../../crates/uctp/rvoip-uctp/tests/vectors/subscriber_track/', import.meta.url);
const vectors = readdirSync(dir).filter(name => name.endsWith('.json')).sort()
  .map(name => JSON.parse(readFileSync(new URL(name, dir), 'utf8')));

const nonempty = value => typeof value === 'string' && value.length > 0;
const uint = (value, max) => Number.isSafeInteger(value) && value >= 0 && value <= max;
const fail = message => { throw new Error(message); };

function mediaSection(sdp, mid) {
  const sections = [];
  for (const line of sdp.split('\r\n')) {
    if (line.startsWith('m=')) sections.push([]);
    sections.at(-1)?.push(line);
  }
  return sections.find(lines => lines.includes(`a=mid:${mid}`));
}

function sdpOf(setup) {
  if (setup?.kind !== 'websocket+webrtc') fail('substrate-kind');
  if (!nonempty(setup.sdp)) fail('substrate-sdp-empty');
  return setup.sdp;
}

function validateTrack(payload) {
  const { streams, details = {} } = payload;
  if (!Array.isArray(streams) || streams.length !== 1 || !nonempty(streams[0])) fail('streams-not-one');
  if (!nonempty(details.mid)) fail('invalid-mid');
  if (!uint(details.ssrc, 0xffffffff)) fail('invalid-ssrc');
  if (!uint(details.stream_local_id, 0xffff)) fail('invalid-stream-local-id');
  if ('removed' in details && typeof details.removed !== 'boolean') fail('removed-not-boolean');
  return details;
}

/** Checks one exchange and returns the server's outcome. */
function checkExchange(steps) {
  const offers = new Map(); const announced = new Set();
  const clientOffers = new Map(); const refused = new Set();
  let pending = null, applied = null, unsupported = false, outcome = null;
  for (const { from, envelope: frame } of steps) {
    const update = frame.type === 'connection.update' ? frame.payload : null;
    const setup = update?.details?.substrate_setup ?? null;
    if (from === 'server') {
      if (update?.action === 'renegotiate-media') {
        if (frame.in_reply_to) {
          if (clientOffers.get(frame.in_reply_to)) fail('server-answered-colliding-offer');
          continue;
        }
        offers.set(frame.id, sdpOf(setup ?? fail('reoffer-missing-setup'))); pending = frame.id;
      } else if (update?.action === 'subscriber-track') {
        const details = validateTrack(update);
        if (unsupported) fail('announce-after-unsupported');
        if (pending) fail('announce-before-answer');
        if (!applied) fail('announce-without-offer');
        const section = mediaSection(applied, details.mid) ?? fail('mid-not-in-offer');
        if (details.removed) {
          if (!section.includes('a=inactive')) fail('removed-mline-not-inactive');
        } else if (!section.includes('a=sendonly')) fail('added-mline-not-sendonly');
        else if (!section.some(line => line.startsWith(`a=ssrc:${details.ssrc} `))) fail('ssrc-not-in-offer');
        announced.add(frame.id); outcome = details.removed ? 'removed' : 'added';
      } else if (frame.type === 'error' && clientOffers.get(frame.in_reply_to)) {
        if (frame.payload.code !== 409) fail('glare-refusal-not-409');
        refused.add(frame.in_reply_to);
      } else fail('unexpected-server-envelope');
      continue;
    }
    if (update?.action === 'subscriber-track') fail('client-sent-subscriber-track');
    if (!frame.in_reply_to) {
      if (update?.action !== 'renegotiate-media') fail('unexpected-client-envelope');
      sdpOf(setup ?? fail('client-offer-missing-setup')); clientOffers.set(frame.id, pending !== null);
    } else if (frame.in_reply_to === pending) {
      pending = null;
      if (frame.type === 'error') {
        if ([488, 501].includes(frame.payload.code)) { unsupported = true; outcome = 'unsupported'; }
        else outcome = 'rejected';
      } else if (update?.action === 'renegotiate-media') {
        sdpOf(setup ?? fail('answer-missing-setup')); applied = offers.get(frame.in_reply_to);
      } else if (frame.type === 'ack') { unsupported = true; outcome = 'unsupported'; }
      else fail('unexpected-reoffer-reply');
    } else if (announced.has(frame.in_reply_to)) {
      if (frame.type !== 'ack') fail('announcement-not-acked');
    } else fail('uncorrelated-reply');
  }
  for (const [id, collided] of clientOffers) if (collided && !refused.has(id)) fail('colliding-offer-not-refused');
  return outcome;
}

test('subscriber-track vector files are present', () => assert.equal(vectors.length, 34));

for (const vector of vectors) {
  test(`subscriber-track vector ${vector.name}`, () => {
    if (vector.valid) assert.equal(checkExchange(vector.steps), vector.outcome);
    else {
      assert.ok(vector.error, 'invalid vectors name an error key');
      assert.throws(() => checkExchange(vector.steps), { message: vector.error });
    }
  });
}

test('the client surfaces server-initiated re-offers and announcements to observers', async t => {
  const Socket = class extends EventTarget {
    static last;
    constructor() {
      super(); this.readyState = 0; Socket.last = this;
      queueMicrotask(() => { this.readyState = 1; this.dispatchEvent(new Event('open')); });
    }
    send(serialized) {
      const request = JSON.parse(serialized);
      const answer = (type, payload) => queueMicrotask(() => this.emit(envelope(type, payload, { in_reply_to: request.id })));
      if (request.type === 'auth.hello') answer('auth.challenge', { accepted_methods: ['bearer'], server_capabilities: {} });
      if (request.type === 'auth.response') answer('auth.session', { identity_id: 'participant' });
    }
    emit(frame) { this.dispatchEvent(new MessageEvent('message', { data: JSON.stringify(frame) })); }
    close() { this.readyState = 3; }
  };
  const client = new UctpClient('ws://localhost:1', 'token', { WebSocketImpl: Socket });
  t.after(() => client.close());
  await client.connect();
  const seen = [];
  client.onEvent(frame => seen.push(frame));
  const serverFrames = vectors.find(vector => vector.name === '01_add').steps
    .filter(step => step.from === 'server').map(step => step.envelope);
  for (const frame of serverFrames) Socket.last.emit(frame);
  assert.deepEqual(seen, serverFrames);
});
