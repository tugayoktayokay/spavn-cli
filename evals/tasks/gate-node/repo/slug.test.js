const test = require('node:test');
const assert = require('node:assert');
const { slugify } = require('./slug');

test('plain', () => assert.strictEqual(slugify('Hello World'), 'hello-world'));
test('edges', () => assert.strictEqual(slugify('  Hi there!  '), 'hi-there'));
