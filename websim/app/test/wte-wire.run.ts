// wte-wire.run.ts — entry point: bundle THIS (not wte-wire.test.ts) and run
// the suite. The test file itself is a plain module (also importable by
// ad-hoc diagnostic scripts without triggering the suite).
import { runSuite } from './wte-wire.test';

process.exit(runSuite());
