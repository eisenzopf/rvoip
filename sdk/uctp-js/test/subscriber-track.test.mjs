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
  if (setup?.kind !== 'websocket+webrtc') fail('substrate_setup.kind must be websocket+webrtc');
  if (!nonempty(setup.sdp)) fail('substrate_setup.sdp must be a nonempty string');
  return setup.sdp;
}

function validateTrack(payload) {
  const { streams, details = {} } = payload;
  if (!Array.isArray(streams) || streams.length !== 1 || !nonempty(streams[0])) fail('streams must have exactly one entry');
  if (!nonempty(details.mid)) fail('mid must be a nonempty string');
  if (!uint(details.ssrc, 0xffffffff)) fail('ssrc must be an unsigned 32-bit integer');
  if (!uint(details.stream_local_id, 0xffff)) fail('stream_local_id must be an unsigned 16-bit integer');
  if ('removed' in details && typeof details.removed !== 'boolean') fail('removed must be a boolean');
  return details;
}

/** Checks one exchange and returns the server's outcome. */
function checkExchange(steps) {
  const offers = new Map(); const announced = new Set();
  const clientOffers = new Map(); const refused = new Set();
  let pending = null, applied = null, unsupported = false, outcome = null;
  for (const { from, envelope: frame } of steps) {
    const update = frame.type === 'connection.update' ? frame.payload : null;
    const setup = update?.details?.substrate_setup;
    if (from === 'server') {
      if (update?.action === 'renegotiate-media') {
        if (frame.in_reply_to) {
          if (clientOffers.get(frame.in_reply_to)) fail('impolite server must not answer a colliding client offer');
          continue;
        }
        offers.set(frame.id, sdpOf(setup)); pending = frame.id;
      } else if (update?.action === 'subscriber-track') {
        const details = validateTrack(update);
        if (unsupported) fail('no subscriber-track after an unsupported reply');
        if (pending) fail('subscriber-track must follow the applied answer');
        if (!applied) fail('subscriber-track must follow a server re-offer');
        const section = mediaSection(applied, details.mid) ?? fail('announced mid is not in the re-offer');
        if (details.removed) {
          if (!section.includes('a=inactive')) fail('a removed track m-line must be inactive');
        } else if (!section.includes('a=sendonly') || !section.some(line => line.startsWith(`a=ssrc:${details.ssrc} `))) {
          fail('an added track m-line must be sendonly with a=ssrc');
        }
        announced.add(frame.id); outcome = details.removed ? 'removed' : 'added';
      } else if (frame.type === 'error' && clientOffers.get(frame.in_reply_to)) {
        if (frame.payload.code !== 409) fail('a colliding offer is refused with 409');
        refused.add(frame.in_reply_to);
      } else fail(`unexpected server envelope ${frame.type}`);
      continue;
    }
    if (update?.action === 'subscriber-track') fail('clients never send subscriber-track');
    if (!frame.in_reply_to) {
      if (update?.action !== 'renegotiate-media') fail('unexpected client envelope');
      sdpOf(setup); clientOffers.set(frame.id, pending !== null);
    } else if (frame.in_reply_to === pending) {
      pending = null;
      if (frame.type === 'error') outcome = 'rejected';
      else if (update?.action === 'renegotiate-media' && setup) { sdpOf(setup); applied = offers.get(frame.in_reply_to); }
      else if (frame.type === 'ack' || update?.action === 'renegotiate-media') { unsupported = true; outcome = 'unsupported'; }
      else fail('unexpected reply to a re-offer');
    } else if (announced.has(frame.in_reply_to)) {
      if (frame.type !== 'ack') fail('subscriber-track is acknowledged with ack');
    } else fail('client reply must correlate to a server envelope');
  }
  for (const [id, collided] of clientOffers) if (collided && !refused.has(id)) fail('a colliding client offer must be refused with 409');
  return outcome;
}

test('subscriber-track vector files are present', () => assert.ok(vectors.length >= 29));

for (const vector of vectors) {
  test(`subscriber-track vector ${vector.name}`, () => {
    if (vector.valid) assert.equal(checkExchange(vector.steps), vector.outcome);
    else assert.throws(() => checkExchange(vector.steps));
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
