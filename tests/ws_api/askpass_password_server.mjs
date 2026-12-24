// A single-connection SSH fixture for password authentication. Node's crypto
// implements the negotiated algorithms. File descriptor 0 is the accepted
// loopback connection, and stdout reports authentication attempts without data.
import * as crypto from 'node:crypto';
import { Socket } from 'node:net';

const socket = new Socket({ fd: 0, readable: true, writable: true });
const incoming = socket[Symbol.asyncIterator]();
let pending = Buffer.alloc(0);

async function fill(size) {
  while (pending.length < size) {
    const next = await incoming.next();
    if (next.done) return false;
    pending = Buffer.concat([pending, next.value]);
  }
  return true;
}

async function take(size) {
  if (!await fill(size)) throw new Error('truncated packet');
  const bytes = pending.subarray(0, size);
  pending = pending.subarray(size);
  return bytes;
}

function u32(number) {
  const bytes = Buffer.alloc(4);
  bytes.writeUInt32BE(number);
  return bytes;
}

function field(value) {
  const bytes = Buffer.from(value);
  return Buffer.concat([u32(bytes.length), bytes]);
}

function message(type, ...fields) {
  return Buffer.concat([Buffer.from([type]), ...fields]);
}

function fields(payload, offset = 1) {
  return () => {
    const size = payload.readUInt32BE(offset);
    offset += 4;
    const value = payload.subarray(offset, offset + size);
    offset += size;
    return value;
  };
}

const sha256 = bytes => crypto.createHash('sha256').update(bytes).digest();
const mac = (key, seq, bytes) =>
  crypto.createHmac('sha256', key).update(u32(seq)).update(bytes).digest();
let recvSeq = 0;
let sendSeq = 0;
let encrypt, decrypt, recvMac, sendMac;

function send(payload) {
  const block = encrypt ? 16 : 8;
  let padding = block - ((5 + payload.length) % block);
  if (padding < 4) padding += block;
  const packet = Buffer.concat([u32(1 + payload.length + padding),
    Buffer.from([padding]), payload, crypto.randomBytes(padding)]);
  socket.write(encrypt ? Buffer.concat([
    encrypt.update(packet), mac(sendMac, sendSeq, packet),
  ]) : packet);
  sendSeq++;
}

async function receive() {
  if (!await fill(1)) return null;
  const start = decrypt ? decrypt.update(await take(16)) : await take(5);
  const size = start.readUInt32BE();
  if (size < 6 || size > 32768) throw new Error('invalid packet size');
  const rest = await take(4 + size - start.length);
  const packet = Buffer.concat([start, decrypt ? decrypt.update(rest) : rest]);
  if (decrypt && !crypto.timingSafeEqual(await take(32), mac(recvMac, recvSeq, packet))) {
    throw new Error('invalid packet MAC');
  }
  recvSeq++;
  return packet.subarray(5, packet.length - packet[4]);
}

function expect(payload, type) {
  if (payload?.[0] !== type) throw new Error(`expected SSH message ${type}, got ${payload?.[0]}`);
  return payload;
}

async function serve() {
  const banner = 'SSH-2.0-LoopbackPasswordFixture';
  socket.write(`${banner}\r\n`);
  let peerBanner = '';
  while (!peerBanner.endsWith('\n')) peerBanner += (await take(1)).toString();
  const algorithms = [
    'curve25519-sha256', 'ssh-ed25519', 'aes128-ctr', 'aes128-ctr',
    'hmac-sha2-256', 'hmac-sha2-256', 'none', 'none', '', '',
  ];
  const ours = message(20, crypto.randomBytes(16), ...algorithms.map(field), Buffer.alloc(5));
  send(ours);
  const theirs = expect(await receive(), 20);
  const peerKey = fields(expect(await receive(), 30))();
  const host = crypto.generateKeyPairSync('ed25519');
  const hostKey = Buffer.concat([field('ssh-ed25519'),
    field(host.publicKey.export({ format: 'der', type: 'spki' }).subarray(-32))]);
  const exchange = crypto.generateKeyPairSync('x25519');
  const exchangeDer = exchange.publicKey.export({ format: 'der', type: 'spki' });
  const ourKey = exchangeDer.subarray(-32);
  const peer = crypto.createPublicKey({ format: 'der', type: 'spki',
    key: Buffer.concat([exchangeDer.subarray(0, -32), peerKey]) });
  let shared = crypto.diffieHellman({ privateKey: exchange.privateKey, publicKey: peer });
  while (shared[0] === 0) shared = shared.subarray(1);
  if (shared[0] & 0x80) shared = Buffer.concat([Buffer.of(0), shared]);
  const encoded = field(shared);
  const hash = sha256(Buffer.concat([
    field(peerBanner.trimEnd()), field(banner), field(theirs), field(ours),
    field(hostKey), field(peerKey), field(ourKey), encoded,
  ]));
  const signature = Buffer.concat([field('ssh-ed25519'),
    field(crypto.sign(null, hash, host.privateKey))]);
  send(message(31, field(hostKey), field(ourKey), field(signature)));
  send(message(21));
  expect(await receive(), 21);
  const derive = letter => sha256(Buffer.concat([encoded, hash, Buffer.from(letter), hash]));
  decrypt = crypto.createDecipheriv('aes-128-ctr', derive('C').subarray(0, 16), derive('A').subarray(0, 16));
  encrypt = crypto.createCipheriv('aes-128-ctr', derive('D').subarray(0, 16), derive('B').subarray(0, 16));
  recvMac = derive('E');
  sendMac = derive('F');

  expect(await receive(), 5);
  send(message(6, field('ssh-userauth')));
  let packet;
  let channel;
  let authenticated = false;
  while ((packet = await receive())) {
    if (!authenticated && packet[0] !== 1 && packet[0] !== 50) {
      throw new Error('expected user authentication');
    }
    switch (packet[0]) {
      case 1: // disconnect
      case 97: // channel close
        return;
      case 50: { // userauth request
        const read = fields(packet);
        const user = read();
        const service = read();
        const method = read().toString();
        if (method === 'password') {
          // A password request's boolean precedes the password string.
          const offset = 1 + field(user).length + field(service).length + field(method).length;
          const matched = packet[offset] === 0 &&
            fields(packet, offset + 1)().equals(Buffer.from(process.env.FIXTURE_PASSWORD));
          process.stdout.write(matched ? 'accepted\n' : 'rejected\n');
          if (matched) {
            authenticated = true;
            send(message(52));
            break;
          }
        }
        send(message(51, field('password'), Buffer.of(0)));
        break;
      }
      case 90: // session channel open
        channel = packet.readUInt32BE(1 + field('session').length);
        send(message(91, u32(channel), u32(0), u32(65536), u32(32768)));
        break;
      case 98: { // channel request
        const kind = fields(packet, 5)().toString();
        if (kind !== 'exec') break;
        send(message(99, u32(channel)));
        send(message(94, u32(channel), field('logged in\n')));
        send(message(98, u32(channel), field('exit-status'), Buffer.of(0), u32(0)));
        send(message(96, u32(channel)));
        send(message(97, u32(channel)));
        break;
      }
    }
  }
}

try {
  await serve();
} catch (error) {
  if (error.code !== 'ECONNRESET' && error.code !== 'EPIPE') throw error;
} finally {
  socket.end();
}
