import { deflateSync } from 'node:zlib';

const CRC = Uint32Array.from({ length: 256 }, (_, n) => {
	let c = n;
	for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
	return c >>> 0;
});

function crc32(buf: Uint8Array): number {
	let c = 0xffffffff;
	for (const b of buf) c = (CRC[(c ^ b) & 0xff] as number) ^ (c >>> 8);
	return (c ^ 0xffffffff) >>> 0;
}

function chunk(type: string, data: Uint8Array): Buffer {
	const body = Buffer.concat([Buffer.from(type, 'ascii'), data]);
	const out = Buffer.alloc(body.length + 8);
	out.writeUInt32BE(data.length, 0);
	body.copy(out, 4);
	out.writeUInt32BE(crc32(body), body.length + 4);
	return out;
}

/** A small PNG: a vertical gradient of the colour in the first six hex digits of `hash`, with a light stripe. Fixture use only. */
export function fixturePng(hash: string, width = 160, height = 100): Buffer {
	const hex = /^[0-9a-f]{6}/.exec(hash)?.[0] ?? '58a6ff';
	const rgb = [0, 2, 4].map((i) => parseInt(hex.slice(i, i + 2), 16));
	const rows: Buffer[] = [];
	for (let y = 0; y < height; y++) {
		const row = Buffer.alloc(1 + width * 3);
		const shade = 0.55 + (0.45 * y) / height;
		for (let x = 0; x < width; x++) {
			const stripe = Math.floor(x / 20) % 2 === 0 ? 1 : 0.85;
			for (let c = 0; c < 3; c++) row[1 + x * 3 + c] = Math.min(255, Math.round((rgb[c] as number) * shade * stripe));
		}
		rows.push(row);
	}
	const ihdr = Buffer.alloc(13);
	ihdr.writeUInt32BE(width, 0);
	ihdr.writeUInt32BE(height, 4);
	ihdr.set([8, 2, 0, 0, 0], 8);
	return Buffer.concat([
		Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
		chunk('IHDR', ihdr),
		chunk('IDAT', deflateSync(Buffer.concat(rows))),
		chunk('IEND', Buffer.alloc(0))
	]);
}
