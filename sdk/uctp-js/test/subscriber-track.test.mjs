// Wire vectors for connection.update action subscriber-track
// (CONVERSATION_PROTOCOL.md §7.7), shared with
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

function mediaSection(sdp, mid) {
  const sections = [];
  for (const line of sdp.split('\r\n')) {
    if (line.startsWith('m=')) sections.push([]);
    sections.at(-1)?.push(line);
  }
  return sections.find(lines => lines.includes(`a=mid:${mid}`));
}

function validateSetup(setup) {
  if (setup?.kind !== 'websocket+webrtc') throw new Error('substrate_setup.kind must be websocket+webrtc');
  if (!nonempty(setup.sdp)) throw new Error('substrate_setup.sdp must be a nonempty string');
  return setup.sdp;
}

/** Validates a subscriber-track announcement; returns its payload. */
function validateAnnounce(frame) {
  if (frame.type !== 'connection.update') throw new Error('type must be connection.update');
  if (!nonempty(frame.connid)) throw new Error('connid is required');
  const { action, streams, details = {} } = frame.payload;
  if (action !== 'subscriber-track') throw new Error('action must be subscriber-track');
  if (!Array.isArray(streams) || streams.length !== 1 || !nonempty(streams[0])) throw new Error('streams must have exactly one entry');
  if (!['add', 'remove'].includes(details.op)) throw new Error('op must be add or remove');
  if (!nonempty(details.mid)) throw new Error('mid must be a nonempty string');
  if (!uint(details.ssrc, 0xffffffff)) throw new Error('ssrc must be an unsigned 32-bit integer');
  if (!uint(details.stream_local_id, 0xffff)) throw new Error('stream_local_id must be an unsigned 16-bit integer');
  if ('kind' in details && !['audio', 'video', 'screenshare'].includes(details.kind)) throw new Error('kind must be audio, video or screenshare');
  if ('from_participant' in details && !nonempty(details.from_participant)) throw new Error('from_participant must be a nonempty string');
  if ('substrate_setup' in details) {
    const section = mediaSection(validateSetup(details.substrate_setup), details.mid);
    if (!section) throw new Error('sdp has no m-line for mid');
    const ok = details.op === 'add'
      ? section.some(line => line.startsWith(`a=ssrc:${details.ssrc} `))
      : section.includes('a=inactive');
    if (!ok) throw new Error(`sdp m-line for mid does not match ${details.op}`);
  }
  return frame.payload;
}

function replyOutcome(announce, reply) {
  if (reply.in_reply_to !== announce.id) throw new Error('reply must correlate to the announcement');
  const offered = 'substrate_setup' in announce.payload.details;
  if (reply.type === 'error') return 'rejected';
  if (reply.type === 'ack') return offered ? 'unsupported' : 'acknowledged';
  if (reply.type !== 'connection.update') throw new Error('reply must be ack, error or connection.update');
  if (!offered) throw new Error('an SDP answer requires an offer');
  assert.equal(reply.payload.action, 'subscriber-track');
  assert.deepEqual(reply.payload.streams, announce.payload.streams);
  validateSetup(reply.payload.details?.substrate_setup);
  return 'answered';
}

test('subscriber-track vector files are present', () => assert.ok(vectors.length >= 21));

for (const vector of vectors) {
  test(`subscriber-track vector ${vector.name}`, () => {
    if (!vector.valid) {
      assert.throws(() => validateAnnounce(vector.announce));
      return;
    }
    validateAnnounce(vector.announce);
    if (vector.reply) assert.equal(replyOutcome(vector.announce, vector.reply), vector.reply_outcome);
  });
}

test('the client surfaces a server-initiated subscriber-track update to observers and can answer it', async t => {
  const Socket = class extends EventTarget {
    static last;
    constructor() {
      super(); this.readyState = 0; this.sent = []; Socket.last = this;
      queueMicrotask(() => { this.readyState = 1; this.dispatchEvent(new Event('open')); });
    }
    send(serialized) {
      const request = JSON.parse(serialized); this.sent.push(request);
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
  const { announce, reply } = vectors.find(vector => vector.reply_outcome === 'answered');
  Socket.last.emit(announce);
  assert.deepEqual(seen, [announce]);
  // The reply is a correlated envelope the application sends without awaiting a response.
  const { v, type, id, ts, in_reply_to, payload, ...ids } = reply;
  const frame = envelope(type, payload, { ...ids, in_reply_to });
  assert.equal(replyOutcome(announce, frame), 'answered');
});
