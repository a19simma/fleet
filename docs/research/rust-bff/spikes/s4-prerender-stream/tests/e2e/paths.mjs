import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));

/** The s4 crate root. */
export const CRATE = path.resolve(here, '../..');

/** Where every run writes its logs, one fresh directory per run. */
export const OUT_DIR = path.join(here, 'out');

/** Cargo's debug output directory for this crate. */
export const DEBUG_DIR = path.join(process.env.CARGO_TARGET_DIR ?? path.join(CRATE, 'target'), 'debug');
