// The traffic measurement's HTTP and WebSocket parser (e2e/traffic/proxy.ts).
import { describe, expect, test } from 'vitest';

import { Recorder } from '../e2e/traffic/proxy';

/** A recorder on a clock the test moves. */
function setup() {
  let time = 0;
  const recorder = new Recorder(() => time);
  return { recorder, connection: recorder.connect(), at: (t: number) => (time = t) };
}

const bytes = (s: string) => Buffer.from(s, 'latin1');

/** Feeds `s` a few bytes at a time, so every boundary falls across chunks somewhere. */
function trickle(feed: (d: Buffer) => void, s: string): void {
  for (let i = 0; i < s.length; i += 3) feed(bytes(s.slice(i, i + 3)));
}

describe('traffic proxy parser', () => {
  test('headers split across chunks, content-length bodies, two requests on one socket', () => {
    const { recorder, connection } = setup();
    recorder.phase('p');
    const get = 'GET /v1/state?since=4 HTTP/1.1\r\nHost: x\r\n\r\n';
    const got = 'HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello';
    const post = 'POST /v1/blobs HTTP/1.1\r\ncontent-length: 3\r\n\r\nabc';
    const posted = 'HTTP/1.1 204 No Content\r\n\r\n';
    trickle(connection.up, get);
    trickle(connection.down, got);
    trickle(connection.up, post);
    trickle(connection.down, posted);
    expect(recorder.requests).toMatchObject([
      { method: 'GET', path: '/v1/state', status: 200, up: get.length, down: got.length },
      { method: 'POST', path: '/v1/blobs', status: 204, up: post.length, down: posted.length },
    ]);
    expect(recorder.summary('p')).toMatchObject({
      requests: 2,
      bytesUp: get.length + post.length,
      bytesDown: got.length + posted.length,
      byRequest: { 'GET /v1/state': { count: 1, up: get.length, down: got.length } },
    });
  });

  test('chunked bodies end at the last chunk', () => {
    const { recorder, connection } = setup();
    const post = 'POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nwxyz\r\n0\r\n\r\n';
    const answer = 'HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nb;x=1\r\n0123456789a\r\n0\r\nT: 1\r\n\r\n';
    trickle(connection.up, post);
    trickle(connection.down, answer);
    trickle(connection.up, 'GET /b HTTP/1.1\r\n\r\n');
    trickle(connection.down, 'HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n');
    expect(recorder.requests).toMatchObject([
      { path: '/a', status: 200, up: post.length, down: answer.length },
      { path: '/b', status: 200 },
    ]);
  });

  test('WebSocket frames after a 101, keepalives, and how long it was up', () => {
    const { recorder, connection, at } = setup();
    at(1000);
    recorder.phase('p');
    connection.up(bytes('GET /v1/push HTTP/1.1\r\nUpgrade: websocket\r\n\r\n'));
    at(2000);
    const switching = 'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n';
    // The server's first frame can arrive in the same packet.
    connection.down(Buffer.concat([bytes(switching), Buffer.from([0x81, 1, 0x20])]));
    const masked = Buffer.from([0x81, 0x83, 1, 2, 3, 4, 9, 9, 9]);
    connection.up(masked.subarray(0, 4));
    connection.up(masked.subarray(4));
    connection.down(Buffer.concat([Buffer.from([0x82, 126, 0, 200]), Buffer.alloc(200)]));
    at(4000);
    connection.close();
    at(5000);
    expect(recorder.frames).toMatchObject([
      { direction: 'down', opcode: 1, bytes: 3, keepalive: true },
      { direction: 'up', opcode: 1, bytes: 9, keepalive: false },
      { direction: 'down', opcode: 2, bytes: 204, keepalive: false },
    ]);
    expect(recorder.summary('p')).toMatchObject({
      seconds: 4,
      requests: 1,
      wsOpened: 1,
      wsUpFraction: 0.5,
      keepaliveFrames: 1,
      bytesDown: switching.length + 207,
    });
  });
});
