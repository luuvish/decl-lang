// The IR corpus (tests/ir/) through the Stage 1 semantic core API: every
// case's answer (scripts/ir-corpus.ts, the driver the parity harness runs)
// against tests/ir/expected.json (exact structure and key order).
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { runAll, root, type Answer } from '../scripts/ir-corpus.ts';
import { check, total } from './common/check.ts';

const { cases, answers } = await runAll();
const expected: Answer[] = JSON.parse(readFileSync(join(root, 'tests/ir/expected.json'), 'utf8'));
console.log('== ir: the corpus against tests/ir/expected.json ==');
check(
  'every case answered',
  answers.length === expected.length,
  `${answers.length} of ${expected.length}`,
);
for (let i = 0; i < Math.min(answers.length, expected.length); i++) {
  const got = JSON.parse(JSON.stringify(answers[i]));
  const same = isDeepStrictEqual(got, expected[i]) && JSON.stringify(got) === JSON.stringify(expected[i]);
  check(
    cases[i].name,
    same,
    same
      ? ''
      : `\n       expected ${JSON.stringify(expected[i])}\n       got      ${JSON.stringify(got)}`,
  );
}
total();
