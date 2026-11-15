import { writeFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { readHostileRanges, renderModule } from './hostile-source.js';

writeFileSync(fileURLToPath(new URL('../src/lib/hostile-ranges.ts', import.meta.url)), renderModule(readHostileRanges()));
