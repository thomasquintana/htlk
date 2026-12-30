// Independent checks for the small creation vector, not a general CBOR codec.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { encodeSourceValue } from "./source-package-digest.mjs";

function encode(value) {
  if (value === null) return Buffer.of(0xf6);
  if (typeof value === "string") return encodeSourceValue(value);
  if (Buffer.isBuffer(value)) {
    assert(value.length >= 24 && value.length <= 255);
    return Buffer.concat([Buffer.of(0x58, value.length), value]);
  }
  if (Array.isArray(value)) {
    assert(value.length < 24);
    return Buffer.concat([Buffer.of(0x80 + value.length), ...value.map(encode)]);
  }
  assert(Number.isInteger(value) && value >= 0 && value < 24);
  return Buffer.of(value);
}

function checkCreation(segment) {
  const [format, version, namespace, run, first, last, previous, batches] = segment;
  assert.equal(segment.length, 8);
  assert.equal(format, "htlk.journal");
  assert.equal(version, "0.1");
  assert(namespace.length && run.length);
  assert.equal(first, 1);
  assert.equal(previous, null);
  let next = first;
  for (const [id, start, end, entries] of batches) {
    assert(id.length && entries.length);
    assert.equal(start, next);
    for (const [sequence, kind, recordVersion, , , , command, payload] of entries) {
      assert.equal(sequence, next++);
      assert.equal(recordVersion, version);
      assert.equal(kind, "run_created");
      assert.equal(sequence, 1);
      assert.equal(command, null);
      assert.equal(payload.length, 2);
      for (const digest of payload) assert.match(digest, /^sha256:[0-9a-f]{64}$/);
    }
    assert.equal(end, next - 1);
  }
  assert.equal(last, next - 1);
  assert.equal(last, 1);
}

export function checkJournal(source) {
  const read = name => readFileSync(new URL(name, import.meta.url), "utf8");
  const grammar = read("execution-journal.cddl");
  const names = rule => [...grammar.match(new RegExp(`^${rule} = [^\\n]+(?:\\n +[^\\n]+)*`, "m"))[0]
    .matchAll(/"([a-z_]+)"/g)].map(match => match[1]);
  const families = source.split("families! {")[1].split("}")[0];
  assert.deepEqual(names("family"), [...families.matchAll(/=> "([a-z_]+)"/g)].map(m => m[1]));
  const events = source.split("impl JournalEvent {")[1].split("}")[0];
  assert.deepEqual(names("kind").sort(), [...events.matchAll(/"([a-z_]+)" =>/g)].map(m => m[1]).sort());
  const { segment, digest, invalid } = JSON.parse(read("examples/execution-journal.json"));
  checkCreation(segment);
  for (const { path, value } of invalid) {
    const candidate = structuredClone(segment);
    const parent = path.slice(0, -1).reduce((array, key) => array[key], candidate);
    parent[path.at(-1)] = value;
    assert.throws(() => checkCreation(candidate), assert.AssertionError);
  }
  const entry = segment[7][0][3][0];
  entry[7] = encode(entry[7]);
  assert.equal("sha256:" + createHash("sha256").update(encode(segment)).digest("hex"), digest);
  return 1 + invalid.length;
}
