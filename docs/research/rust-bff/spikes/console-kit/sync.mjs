/**
 * Copies the console kit into a PoC and verifies copies by sha256 manifest.
 *
 * Usage: `node sync.mjs --manifest | --check-self | <target> | --check <target>`; files land in `<target>/web/src/lib/console`.
 * Exit 0 on success, 1 on drift, missing or extra files, 2 on refusal or usage error.
 */
import { createHash } from 'node:crypto';
import { copyFileSync, lstatSync, mkdirSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path';

const KIT = realpathSync(import.meta.dirname);
const SRC = join(KIT, 'src', 'lib');
const MANIFEST = join(KIT, 'manifest.json');
const DEST = join('web', 'src', 'lib', 'console');
const MANIFEST_NAME = 'manifest.json';

class Refusal extends Error {}

/**
 * Returns the lstat of a path, or undefined when it does not exist.
 * @param {string} p
 */
function lstatOrNone(p) {
	try {
		return lstatSync(p);
	} catch (e) {
		const code = /** @type {NodeJS.ErrnoException} */ (e).code;
		if (code === 'ENOENT') return undefined;
		if (code === 'ENOTDIR') throw new Refusal('refused: not a directory');
		throw e;
	}
}

/**
 * Lists files under a root as sorted posix paths, refusing any symlink.
 * @param {string} root
 * @param {string} label prefix used in refusal messages
 * @returns {string[]}
 */
function walk(root, label) {
	/** @type {string[]} */
	const out = [];
	/** @param {string} dir */
	const visit = (dir) => {
		for (const e of readdirSync(dir, { withFileTypes: true })) {
			const p = join(dir, e.name);
			const rel = relative(root, p).split(sep).join('/');
			if (e.isSymbolicLink()) throw new Refusal(`refused: symlink ${label}${rel}`);
			if (e.isDirectory()) visit(p);
			else if (e.isFile()) out.push(rel);
		}
	};
	visit(root);
	return out.sort();
}

/** @param {string} rel */
function shipped(rel) {
	return !rel.endsWith('.test.ts');
}

/** @param {string} p */
function sha256(p) {
	return createHash('sha256').update(readFileSync(p)).digest('hex');
}

/** Builds the manifest object from current kit sources. */
function buildManifest() {
	const pkg = JSON.parse(readFileSync(join(KIT, 'package.json'), 'utf8'));
	/** @type {Record<string, string>} */
	const files = {};
	for (const rel of walk(SRC, 'src/lib/').filter(shipped)) files[rel] = sha256(join(SRC, rel));
	return { version: `${pkg.name}@${pkg.version}`, source: 'docs/research/rust-bff/spikes/console-kit/src/lib', files };
}

/** @param {unknown} m */
function serialise(m) {
	return `${JSON.stringify(m, null, '\t')}\n`;
}

/**
 * Canonicalises a path through its nearest existing ancestor, keeping the missing suffix.
 * @param {string} p absolute path
 * @returns {string}
 */
function canonical(p) {
	const parent = dirname(p);
	const st = lstatOrNone(p);
	if (st || parent === p) {
		try {
			return realpathSync(p);
		} catch (e) {
			const code = /** @type {NodeJS.ErrnoException} */ (e).code;
			if (code === 'ENOENT' && st?.isSymbolicLink()) throw new Refusal('refused: dangling symlink');
			if (code === 'ENOTDIR') throw new Refusal('refused: not a directory');
			throw e;
		}
	}
	const base = canonical(parent);
	if (lstatOrNone(base)?.isDirectory() === false) throw new Refusal('refused: not a directory');
	return join(base, relative(parent, p));
}

/**
 * Resolves the target once and refuses one inside the kit or a symlinked destination path.
 * @param {string} arg
 */
function destination(arg) {
	const target = canonical(resolve(arg));
	const rel = relative(KIT, target);
	if (rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel))) throw new Refusal('refused: target inside kit');
	const top = lstatOrNone(target);
	if (top && !top.isDirectory()) throw new Refusal('refused: not a directory');
	let p = target;
	for (const part of DEST.split(sep)) {
		p = join(p, part);
		const st = lstatOrNone(p);
		if (st?.isSymbolicLink()) throw new Refusal(`refused: symlink ${relative(target, p).split(sep).join('/')}`);
		if (st && !st.isDirectory()) throw new Refusal('refused: not a directory');
	}
	return p;
}

/** @param {string} dest */
function copy(dest) {
	const manifest = buildManifest();
	const present = lstatOrNone(dest) ? walk(dest, '') : [];
	for (const rel of present) if (rel !== MANIFEST_NAME && !Object.hasOwn(manifest.files, rel)) rmSync(join(dest, rel));
	for (const rel of Object.keys(manifest.files)) {
		const to = join(dest, rel);
		mkdirSync(dirname(to), { recursive: true });
		copyFileSync(join(SRC, rel), to);
	}
	writeFileSync(join(dest, MANIFEST_NAME), serialise(manifest));
	return 0;
}

/**
 * Compares a directory against a manifest and prints each mismatch.
 * @param {string} dir
 * @param {Record<string, string>} files
 * @param {string[]} present
 */
function compare(dir, files, present) {
	/** @type {string[]} */
	const problems = [];
	for (const [rel, hash] of Object.entries(files)) {
		if (!present.includes(rel)) problems.push(`missing: ${rel}`);
		else if (sha256(join(dir, rel)) !== hash) problems.push(`drift: ${rel}`);
	}
	for (const rel of present) if (!Object.hasOwn(files, rel)) problems.push(`extra: ${rel}`);
	for (const line of problems) process.stderr.write(`${line}\n`);
	return problems.length ? 1 : 0;
}

/** @param {string} dest */
function check(dest) {
	const kit = JSON.parse(readFileSync(MANIFEST, 'utf8'));
	const present = lstatOrNone(dest) ? walk(dest, '').filter((r) => r !== MANIFEST_NAME) : [];
	return compare(dest, kit.files, present);
}

function checkSelf() {
	const current = serialise(buildManifest());
	const stored = lstatOrNone(MANIFEST) ? readFileSync(MANIFEST, 'utf8') : '';
	if (current === stored) return 0;
	process.stderr.write('drift: manifest.json is stale, run node sync.mjs --manifest\n');
	return 1;
}

/** @param {string[]} argv */
function main(argv) {
	const [a, b, ...rest] = argv;
	if (rest.length === 0 && a === '--manifest' && b === undefined) {
		writeFileSync(MANIFEST, serialise(buildManifest()));
		return 0;
	}
	if (rest.length === 0 && a === '--check-self' && b === undefined) return checkSelf();
	if (rest.length === 0 && a === '--check' && b !== undefined && !b.startsWith('--')) return check(destination(b));
	if (rest.length === 0 && a !== undefined && !a.startsWith('--') && b === undefined) return copy(destination(a));
	process.stderr.write(
		'usage: node sync.mjs --manifest | --check-self | <target> | --check <target>; files land in <target>/web/src/lib/console\n'
	);
	return 2;
}

try {
	process.exitCode = main(process.argv.slice(2));
} catch (e) {
	if (!(e instanceof Refusal)) throw e;
	process.stderr.write(`${e.message}\n`);
	process.exitCode = 2;
}
