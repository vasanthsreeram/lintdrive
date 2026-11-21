import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import worker, { inodeKeyHexFromEntryValue } from "../src/index.ts";

/**
 * In-memory SQLite adapter matching Cloudflare D1's `D1Database` & `withSession`
 * contract, including atomic `batch()` transactions with full rollback on error.
 */
function createMockD1() {
  const sqlite = new DatabaseSync(":memory:");
  let bookmarkSeq = 1;
  const sessionCalls = [];

  function makePrepared(sql, bound = [], sessionMeta) {
    return {
      bind(...values) {
        return makePrepared(sql, values, sessionMeta);
      },
      async first() {
        const stmt = sqlite.prepare(sql);
        const row = stmt.get(...bound);
        return row ?? null;
      },
      async all() {
        const stmt = sqlite.prepare(sql);
        const isReader = /^\s*SELECT\b/i.test(sql);
        if (isReader) {
          const results = stmt.all(...bound);
          return { results, success: true, meta: { ...sessionMeta } };
        }
        const info = stmt.run(...bound);
        bookmarkSeq += 1;
        return {
          results: [],
          success: true,
          meta: { ...sessionMeta, changes: Number(info.changes ?? 0) },
        };
      },
      async run() {
        const stmt = sqlite.prepare(sql);
        const info = stmt.run(...bound);
        bookmarkSeq += 1;
        return {
          results: [],
          success: true,
          meta: { ...sessionMeta, changes: Number(info.changes ?? 0) },
        };
      },
      _sql: sql,
      _bound: bound,
    };
  }

  function makeSession(constraint) {
    const servedByPrimary = constraint === "first-primary";
    const meta = {
      served_by_primary: servedByPrimary,
      served_by_region: servedByPrimary ? "APAC" : "WEUR",
    };
    let currentBookmark = `bm-${bookmarkSeq}`;
    sessionCalls.push(constraint);

    return {
      prepare(sql) {
        return makePrepared(sql, [], meta);
      },
      async batch(statements) {
        sqlite.exec("BEGIN IMMEDIATE");
        const out = [];
        try {
          for (const st of statements) {
            const sql = st._sql;
            const bound = st._bound;
            const compiled = sqlite.prepare(sql);
            if (/^\s*SELECT\b/i.test(sql)) {
              const results = compiled.all(...bound);
              out.push({ results, success: true, meta: { ...meta } });
            } else {
              const info = compiled.run(...bound);
              out.push({
                results: [],
                success: true,
                meta: { ...meta, changes: Number(info.changes ?? 0) },
              });
            }
          }
          sqlite.exec("COMMIT");
          bookmarkSeq += 1;
          currentBookmark = `bm-${bookmarkSeq}`;
          return out;
        } catch (err) {
          sqlite.exec("ROLLBACK");
          throw err;
        }
      },
      getBookmark() {
        return currentBookmark;
      },
    };
  }

  return {
    sqlite,
    sessionCalls,
    db: {
      prepare(sql) {
        return makePrepared(sql, [], { served_by_primary: true, served_by_region: "APAC" });
      },
      batch(stmts) {
        return makeSession("first-primary").batch(stmts);
      },
      withSession(constraint = "first-unconstrained") {
        return makeSession(constraint);
      },
    },
  };
}

const TEST_TOKEN = "unit-test-bearer-token-only";

function toHex(buf) {
  return Buffer.from(buf).toString("hex").toUpperCase();
}

function toB64(buf) {
  return Buffer.from(buf).toString("base64");
}

async function call(env, path, body, headers = {}, method = "POST") {
  const req = new Request(`https://d1-meta.example${path}`, {
    method,
    headers: {
      authorization: `Bearer ${TEST_TOKEN}`,
      "content-type": "application/json",
      ...headers,
    },
    body: method === "POST" ? JSON.stringify(body) : undefined,
  });
  const res = await worker.fetch(req, env);
  const json = await res.json();
  return { status: res.status, headers: res.headers, json };
}

test("auth fails closed when token missing or wrong", async () => {
  const { db } = createMockD1();

  // Missing server secret -> 503
  const r503 = await worker.fetch(
    new Request("https://d1-meta.example/v1/get", {
      method: "POST",
      headers: { authorization: `Bearer ${TEST_TOKEN}` },
      body: JSON.stringify({ k: toHex("a") }),
    }),
    { DB: db },
  );
  assert.equal(r503.status, 503);

  // Wrong token -> 401
  const r401 = await worker.fetch(
    new Request("https://d1-meta.example/v1/get", {
      method: "POST",
      headers: { authorization: "Bearer wrong-token" },
      body: JSON.stringify({ k: toHex("a") }),
    }),
    { DB: db, META_AUTH_TOKEN: TEST_TOKEN },
  );
  assert.equal(r401.status, 401);

  // Health also requires auth
  const healthAnon = await worker.fetch(new Request("https://d1-meta.example/health"), {
    DB: db,
    META_AUTH_TOKEN: TEST_TOKEN,
  });
  assert.equal(healthAnon.status, 401);
  const health = await worker.fetch(
    new Request("https://d1-meta.example/health", { headers: { authorization: `Bearer ${TEST_TOKEN}` } }),
    { DB: db, META_AUTH_TOKEN: TEST_TOKEN },
  );
  assert.equal(health.status, 200);
  const healthBody = await health.json();
  assert.equal(healthBody.ok, true);
  assert.equal(healthBody.sessions_api, true);
});

test("basic CRUD, empty values, binary keys with NUL/0xFF, and lexicographical scan", async () => {
  const { db } = createMockD1();
  const env = { DB: db, META_AUTH_TOKEN: TEST_TOKEN };

  assert.equal((await call(env, "/v1/init", {})).status, 200);

  // Set keys including empty value and binary NUL / 0xFF
  const k1 = toHex(Buffer.from([0x6b, 0x00, 0x01]));
  const k2 = toHex(Buffer.from([0x6b, 0x00, 0xff]));
  const k3 = toHex(Buffer.from("empty"));
  const res = await call(env, "/v1/txn", {
    observed: [
      { k: k1, ver: 0 },
      { k: k2, ver: 0 },
      { k: k3, ver: 0 },
    ],
    ops: [
      { op: "set", k: k1, v: toB64("v1") },
      { op: "set", k: k2, v: toB64("v2") },
      { op: "set", k: k3, v: "" },
    ],
  });
  assert.equal(res.status, 200);

  // Verify empty value returns found=true, v=""
  const gotEmpty = await call(env, "/v1/get", { k: k3 });
  assert.equal(gotEmpty.status, 200);
  assert.deepEqual(gotEmpty.json, { found: true, v: "", ver: 1 });

  // Missing key returns found=false, ver=0
  const gotMiss = await call(env, "/v1/get", { k: toHex("missing") });
  assert.deepEqual(gotMiss.json, { found: false, ver: 0 });

  // Scan verifies exact byte order: empty (65...) < k\x00\x01 (6B0001) < k\x00\xff (6B00FF)
  const scanned = await call(env, "/v1/scan", { begin: "", end: "", limit: 10 });
  assert.equal(scanned.status, 200);
  assert.equal(scanned.json.has_more, false);
  assert.deepEqual(
    scanned.json.items.map((x) => x.k),
    [k3, k1, k2],
  );

  // Pagination with after cursor
  const page1 = await call(env, "/v1/scan", { begin: "", end: "", limit: 2 });
  assert.equal(page1.json.has_more, true);
  assert.equal(page1.json.items.length, 2);
  const page2 = await call(env, "/v1/scan", { after: page1.json.items[1].k, end: "", limit: 2 });
  assert.equal(page2.json.has_more, false);
  assert.deepEqual(page2.json.items.map((x) => x.k), [k2]);

  // Exist check
  const ex1 = await call(env, "/v1/exist", { begin: toHex("k"), end: toHex("l") });
  assert.equal(ex1.json.exists, true);
  assert.equal(ex1.json.k, k1);
  const ex2 = await call(env, "/v1/exist", { begin: toHex("z"), end: "" });
  assert.equal(ex2.json.exists, false);
});

test("OCC conflict rolls back entire batch atomically", async () => {
  const { db, sqlite } = createMockD1();
  const env = { DB: db, META_AUTH_TOKEN: TEST_TOKEN };
  await call(env, "/v1/init", {});

  const ka = toHex("keyA");
  const kb = toHex("keyB");

  // Seed keyA at ver=1
  const seed = await call(env, "/v1/txn", {
    observed: [{ k: ka, ver: 0 }],
    ops: [{ op: "set", k: ka, v: toB64("v1") }],
  });
  assert.equal(seed.status, 200);

  // Conflicting absence check (keyA already exists!) must abort and NOT write keyB
  const conflictAbsent = await call(env, "/v1/txn", {
    observed: [{ k: ka, ver: 0 }],
    ops: [{ op: "set", k: kb, v: toB64("should-rollback") }],
  });
  assert.equal(conflictAbsent.status, 409);
  assert.equal((await call(env, "/v1/get", { k: kb })).json.found, false);

  // Update keyA to ver=2
  const upd = await call(env, "/v1/txn", {
    observed: [{ k: ka, ver: 1 }],
    ops: [{ op: "set", k: ka, v: toB64("v2") }],
  });
  assert.equal(upd.status, 200);
  assert.equal((await call(env, "/v1/get", { k: ka })).json.ver, 2);

  // Stale version check (expects ver=1, actual is ver=2) must return 409 and leave keyA=v2, keyB absent
  const conflictStale = await call(env, "/v1/txn", {
    observed: [{ k: ka, ver: 1 }],
    ops: [
      { op: "set", k: ka, v: toB64("stale-write") },
      { op: "set", k: kb, v: toB64("should-rollback") },
    ],
  });
  assert.equal(conflictStale.status, 409);
  assert.equal((await call(env, "/v1/get", { k: ka })).json.v, toB64("v2"));
  assert.equal((await call(env, "/v1/get", { k: kb })).json.found, false);

  // Verify SQLite query planner uses primary key seek for OCC check (no full table scan)
  const plan = sqlite
    .prepare(
      "EXPLAIN QUERY PLAN INSERT INTO jfs_occ (id) SELECT 1 WHERE ((SELECT COUNT(*) FROM jfs_kv WHERE k = ? AND ver = ?)) != ?",
    )
    .all(ka, 2, 1);
  const planText = plan.map((r) => r.detail).join(" | ");
  assert.match(planText, /SEARCH jfs_kv USING PRIMARY KEY \(k=\?\)/);
});

test("1-RTT compound lookup and readdir decode JuiceFS BE entry -> LE inodeKey", async () => {
  const { db } = createMockD1();
  const env = { DB: db, META_AUTH_TOKEN: TEST_TOKEN };
  await call(env, "/v1/init", {});

  const prefix = Buffer.from("vol1\xfd", "latin1");
  const prefixHex = toHex(prefix);

  // Build JuiceFS parent=1 (LE), child ino=0x0102030405060708n
  const parentLE = Buffer.alloc(8);
  parentLE.writeBigUInt64LE(1n);

  const childIno = 0x0102030405060708n;
  const childBE = Buffer.alloc(8);
  childBE.writeBigUInt64BE(childIno);
  const entryVal = Buffer.concat([Buffer.from([1]), childBE]); // TypeFile=1 + BE ino

  const childLE = Buffer.alloc(8);
  childLE.writeBigUInt64LE(childIno);

  const entryKey = toHex(Buffer.concat([prefix, Buffer.from("A"), parentLE, Buffer.from("D"), Buffer.from("hello.txt")]));
  const inodeKey = toHex(Buffer.concat([prefix, Buffer.from("A"), childLE, Buffer.from("I")]));

  assert.equal(inodeKeyHexFromEntryValue(toB64(entryVal), prefixHex), inodeKey);

  await call(env, "/v1/txn", {
    ops: [
      { op: "set", k: entryKey, v: toB64(entryVal) },
      { op: "set", k: inodeKey, v: toB64("fake-attr-bytes") },
    ],
  });

  // 1-RTT lookup
  const lookup = await call(env, "/v1/lookup", {
    entry_key: entryKey,
    key_prefix: prefixHex,
    want_attr: true,
  });
  assert.equal(lookup.status, 200);
  assert.equal(lookup.json.found, true);
  assert.equal(lookup.json.entry, toB64(entryVal));
  assert.equal(lookup.json.attr, toB64("fake-attr-bytes"));

  // 1-RTT readdir
  const dirBegin = toHex(Buffer.concat([prefix, Buffer.from("A"), parentLE, Buffer.from("D")]));
  const dirEnd = toHex(Buffer.concat([prefix, Buffer.from("A"), parentLE, Buffer.from("E")]));
  const readdir = await call(env, "/v1/readdir", {
    begin: dirBegin,
    end: dirEnd,
    key_prefix: prefixHex,
    want_attr: true,
    limit: -1,
  });
  assert.equal(readdir.status, 200);
  assert.equal(readdir.json.entries.length, 1);
  assert.equal(readdir.json.entries[0].k, entryKey);
  assert.equal(readdir.json.entries[0].attr, toB64("fake-attr-bytes"));
});

test("D1 Sessions API routing respects mode, consistency, and bookmark headers", async () => {
  const { db, sessionCalls } = createMockD1();
  const env = { DB: db, META_AUTH_TOKEN: TEST_TOKEN };
  await call(env, "/v1/init", {});

  // Read without bookmark -> first-unconstrained (replica)
  const r1 = await call(env, "/v1/get", { k: toHex("x") }, { "x-d1-mode": "read" });
  assert.equal(r1.headers.get("x-d1-served-by-primary"), "false");
  assert.equal(r1.headers.get("x-d1-served-by-region"), "WEUR");
  assert.equal(sessionCalls.at(-1), "first-unconstrained");

  // Write -> first-primary
  const w1 = await call(
    env,
    "/v1/txn",
    { ops: [{ op: "set", k: toHex("x"), v: toB64("1") }] },
    { "x-d1-mode": "write" },
  );
  assert.equal(w1.headers.get("x-d1-served-by-primary"), "true");
  const bm = w1.headers.get("x-d1-bookmark");
  assert.ok(bm && bm.startsWith("bm-"));

  // Read with bookmark -> passes bookmark to withSession
  await call(env, "/v1/get", { k: toHex("x") }, { "x-d1-mode": "read", "x-d1-bookmark": bm });
  assert.equal(sessionCalls.at(-1), bm);

  // Strong consistency read -> first-primary
  await call(
    env,
    "/v1/get",
    { k: toHex("x") },
    { "x-d1-mode": "read", "x-d1-consistency": "strong", "x-d1-bookmark": bm },
  );
  assert.equal(sessionCalls.at(-1), "first-primary");

  // Eventual consistency read -> first-unconstrained even when bookmark header present
  await call(
    env,
    "/v1/get",
    { k: toHex("x") },
    { "x-d1-mode": "read", "x-d1-consistency": "eventual", "x-d1-bookmark": bm },
  );
  assert.equal(sessionCalls.at(-1), "first-unconstrained");
});

test("named database routing via /db/<alias>/v1/* and batched >100 key operations", async () => {
  const m1 = createMockD1();
  const m2 = createMockD1();
  const env = { DB: m1.db, DB_WEUR: m2.db, META_AUTH_TOKEN: TEST_TOKEN };

  await call(env, "/db/weur/v1/init", {});

  // Batch 120 keys (> 100 D1 bound parameter limit) in a single OCC txn + gets
  const keys = [];
  const ops = [];
  const observed = [];
  for (let i = 0; i < 120; i++) {
    const k = toHex(`batch-${String(i).padStart(4, "0")}`);
    keys.push(k);
    observed.push({ k, ver: 0 });
    ops.push({ op: "set", k, v: toB64(`val-${i}`) });
  }
  const commit = await call(env, "/db/weur/v1/txn", { observed, ops });
  assert.equal(commit.status, 200);

  const got = await call(env, "/db/weur/v1/gets", { keys });
  assert.equal(got.status, 200);
  assert.equal(Object.keys(got.json.items).length, 120);

  // Default DB should still be empty/uninitialized (isolation confirmed)
  await call(env, "/v1/init", {});
  const gotDefault = await call(env, "/v1/gets", { keys: [keys[0]] });
  assert.equal(Object.keys(gotDefault.json.items).length, 0);

  // OCC update of all 120 keys at ver=1 (> 45 version checks -> chunked across 3 statements)
  const observedPresent = keys.map((k) => ({ k, ver: 1 }));
  const opsUpdate = keys.map((k, i) => ({ op: "set", k, v: toB64(`val2-${i}`) }));
  const commit2 = await call(env, "/db/weur/v1/txn", { observed: observedPresent, ops: opsUpdate });
  assert.equal(commit2.status, 200);

  // Prefix reset
  const reset = await call(env, "/db/weur/v1/reset", {
    begin: toHex("batch-"),
    end: toHex("batch."),
  });
  assert.equal(reset.status, 200);
  const afterReset = await call(env, "/db/weur/v1/exist", { begin: "", end: "" });
  assert.equal(afterReset.json.exists, false);
});
