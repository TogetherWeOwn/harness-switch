const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { test } = require('node:test');
const assert = require('node:assert/strict');

const readme = readFileSync(join(__dirname, '../../README.md'), 'utf8');
const usage = readme.split('**A usage reading shows the pool.**')[1].split('\n\n')[0];

test('pooled usage explains free Codex windows and blocked accounts', () => {
  assert.match(usage, /30-day window does not count in the weekly average/);
  assert.match(usage, /account with a weekly window and no 30-day reading counts in the 30-day average/);
  assert.match(usage, /Blocking removes an account's remaining capacity in its shortest reported general window/);
  assert.match(usage, /if every account is out, each account’s shortest general window shows 100%.*model-specific windows/);
  assert.match(usage, /Whole percentages shown in `status` can round a small non-zero fraction down to `0%`/);
});
