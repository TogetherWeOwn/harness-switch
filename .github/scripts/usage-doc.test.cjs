const { readFileSync } = require('node:fs');
const { join } = require('node:path');
const { test } = require('node:test');
const assert = require('node:assert/strict');

const readme = readFileSync(join(__dirname, '../../README.md'), 'utf8');
const usage = readme.split('**A usage reading shows the pool.**')[1].split('\n\n')[0];

test('pooled usage explains free Codex windows and blocked accounts', () => {
  assert.match(usage, /30-day window does not count in the weekly average/);
  assert.match(usage, /account with a weekly window counts in the 30-day average/);
  assert.match(usage, /blocked account keeps its own window readings in the average/);
});
