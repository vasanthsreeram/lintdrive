/**
 * Cloudflare Worker exposing Cloudflare D1 as a transactional KV metadata
 * engine for JuiceFS (`d1://`), using D1 Sessions API for global read
 * replication and atomic `session.batch()` OCC commits.
 */

export interface D1Meta {
  served_by?: string;
  served_by_region?: string;
  served_by_primary?: boolean;
  duration?: number;
  rows_read?: number;
  rows_written?: number;
  changes?: number;
}

export interface D1Result<T = Record<string, unknown>> {
  results: T[];
  success: boolean;
  meta?: D1Meta;
}

export interface D1PreparedStatement {
  bind(...values: unknown[]): D1PreparedStatement;
  first<T = Record<string, unknown>>(): Promise<T | null>;
  all<T = Record<string, unknown>>(): Promise<D1Result<T>>;
  run(): Promise<D1Result>;
}

export interface D1DatabaseSession {
  prepare(query: string): D1PreparedStatement;
  batch<T = Record<string, unknown>>(statements: D1PreparedStatement[]): Promise<D1Result<T>[]>;
  getBookmark?(): string | null;
}

export interface D1Database extends D1DatabaseSession {
  withSession?(constraintOrBookmark?: string): D1DatabaseSession;
}

export interface Env {
  DB?: D1Database;
  META_AUTH_TOKEN?: string;
  [key: string]: unknown;
}

interface GetRequest {
  k: string;
}

interface GetsRequest {
  keys: string[];
}

interface ScanRequest {
  begin?: string;
  end?: string;
  after?: string;
  keys_only?: boolean;
  limit?: number;
}

interface ExistRequest {
  begin?: string;
  end?: string;
}

interface LookupRequest {
  entry_key: string;
  key_prefix?: string;
  want_attr?: boolean;
}

interface ReaddirRequest {
  begin: string;
  end: string;
  key_prefix?: string;
  want_attr?: boolean;
  limit?: number;
}

interface ObservedKey {
  k: string;
  ver: number;
}

interface TxnOp {
  op: "set" | "del";
  k: string;
  v?: string;
}

interface TxnRequest {
  observed?: ObservedKey[];
  ops: TxnOp[];
}

interface ResetRequest {
  begin?: string;
  end?: string;
}

const MAX_IN_PARAMS = 90; // D1 limit is 100 bound params per statement
const MAX_VER_CHECKS_PER_STMT = 45; // 45 * 2 + 1 = 91 <= 100
const MAX_UPSERT_ROWS_PER_STMT = 30; // 30 * 2 = 60 <= 100
const DEFAULT_SCAN_LIMIT = 1000;
const MAX_SCAN_LIMIT = 2000;
const HEX_RE = /^[0-9A-F]*$/;

const SCHEMA_STATEMENTS = [
  `CREATE TABLE IF NOT EXISTS jfs_kv (
    k TEXT PRIMARY KEY,
    v TEXT NOT NULL,
    ver INTEGER NOT NULL DEFAULT 1
  ) WITHOUT ROWID`,
  `CREATE TABLE IF NOT EXISTS jfs_occ (
    id INTEGER PRIMARY KEY CHECK (id = 0)
  )`,
];

function isValidHex(value: unknown, allowEmpty = false): value is string {
  if (typeof value !== "string") return false;
  if (!allowEmpty && value.length === 0) return false;
  return value.length % 2 === 0 && HEX_RE.test(value);
}

async function constantTimeEqual(a: string, b: string): Promise<boolean> {
  const enc = new TextEncoder();
  const [da, db] = await Promise.all([
    crypto.subtle.digest("SHA-256", enc.encode(a)),
    crypto.subtle.digest("SHA-256", enc.encode(b)),
  ]);
  const ba = new Uint8Array(da);
  const bb = new Uint8Array(db);
  let diff = 0;
  for (let i = 0; i < ba.length; i++) {
    diff |= ba[i] ^ bb[i];
  }
  return diff === 0;
}

async function authorize(request: Request, env: Env): Promise<Response | null> {
  const expected = env.META_AUTH_TOKEN;
  if (typeof expected !== "string" || expected.length === 0) {
    return jsonResponse({ error: "server auth not configured" }, 503);
  }
  const header = request.headers.get("authorization") ?? "";
  if (!header.startsWith("Bearer ")) {
    return jsonResponse({ error: "unauthorized" }, 401);
  }
  const provided = header.slice("Bearer ".length);
  if (!(await constantTimeEqual(provided, expected))) {
    return jsonResponse({ error: "unauthorized" }, 401);
  }
  return null;
}

function jsonResponse(
  body: unknown,
  status = 200,
  extraHeaders?: Record<string, string>,
): Response {
  const headers = new Headers({
    "content-type": "application/json; charset=utf-8",
    "cache-control": "no-store",
  });
  if (extraHeaders) {
    for (const [k, v] of Object.entries(extraHeaders)) {
      if (v !== "") headers.set(k, v);
    }
  }
  return new Response(JSON.stringify(body), { status, headers });
}

interface SessionContext {
  session: D1DatabaseSession;
  nativeSessions: boolean;
  lastMeta?: D1Meta;
}

function openSession(db: D1Database, request: Request, forcePrimary = false): SessionContext {
  const mode = (request.headers.get("x-d1-mode") ?? "read").toLowerCase();
  const consistency = (request.headers.get("x-d1-consistency") ?? "session").toLowerCase();
  const bookmark = request.headers.get("x-d1-bookmark") ?? "";

  let constraint: string;
  if (forcePrimary || mode === "write" || consistency === "strong") {
    constraint = "first-primary";
  } else if (consistency === "eventual") {
    constraint = "first-unconstrained";
  } else {
    constraint = bookmark !== "" ? bookmark : "first-unconstrained";
  }

  if (typeof db.withSession === "function") {
    return {
      session: db.withSession(constraint),
      nativeSessions: true,
    };
  }
  return {
    session: db,
    nativeSessions: false,
  };
}

function responseHeaders(request: Request, sctx: SessionContext): Record<string, string> {
  const headers: Record<string, string> = {
    "x-d1-sessions": sctx.nativeSessions ? "native" : "fallback",
  };
  const cf = (request as Request & { cf?: { colo?: string } }).cf;
  if (cf?.colo) {
    headers["x-worker-colo"] = cf.colo;
  }
  if (typeof sctx.session.getBookmark === "function") {
    const bookmark = sctx.session.getBookmark();
    if (bookmark) {
      headers["x-d1-bookmark"] = bookmark;
    }
  }
  if (sctx.lastMeta) {
    if (typeof sctx.lastMeta.served_by_primary === "boolean") {
      headers["x-d1-served-by-primary"] = String(sctx.lastMeta.served_by_primary);
    }
    if (sctx.lastMeta.served_by_region) {
      headers["x-d1-served-by-region"] = sctx.lastMeta.served_by_region;
    }
    if (sctx.lastMeta.served_by) {
      headers["x-d1-served-by"] = sctx.lastMeta.served_by;
    }
  }
  return headers;
}

function recordMeta(sctx: SessionContext, result?: D1Result<unknown>): void {
  if (result?.meta) {
    sctx.lastMeta = result.meta;
  }
}

function resolveDatabase(pathname: string, env: Env): { db: D1Database | null; opPath: string; alias: string } {
  // Supports both `/v1/...` (default `env.DB`) and `/db/<alias>/v1/...` (binding `env.DB_<ALIAS>`).
  const match = pathname.match(/^\/db\/([a-zA-Z0-9_-]+)(\/.*)$/);
  if (match) {
    const alias = match[1];
    const opPath = match[2];
    const bindingName = `DB_${alias.toUpperCase().replace(/-/g, "_")}`;
    const candidate = env[bindingName];
    if (candidate && typeof (candidate as D1Database).prepare === "function") {
      return { db: candidate as D1Database, opPath, alias };
    }
    return { db: null, opPath, alias };
  }
  const db = env.DB && typeof env.DB.prepare === "function" ? env.DB : null;
  return { db, opPath: pathname, alias: "default" };
}

function decodeBase64(b64: string): Uint8Array {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) {
    bytes[i] = bin.charCodeAt(i);
  }
  return bytes;
}

const HEX_CHARS = "0123456789ABCDEF";

/**
 * Given a JuiceFS TKV dentry value (Base64 of `[type:1B][ino:8B big-endian]`)
 * and optional volume key prefix (uppercase hex), constructs the corresponding
 * inode attribute key: `<prefix> + 'A'(41) + littleEndian(ino) + 'I'(49)`.
 */
export function inodeKeyHexFromEntryValue(entryBase64: string, keyPrefixHex = ""): string | null {
  const bytes = decodeBase64(entryBase64);
  if (bytes.length < 9) {
    return null;
  }
  let leHex = "";
  for (let i = 8; i >= 1; i--) {
    const b = bytes[i];
    leHex += HEX_CHARS[(b >> 4) & 0xf] + HEX_CHARS[b & 0xf];
  }
  return `${keyPrefixHex}41${leHex}49`;
}

function isOccConflictError(err: unknown): boolean {
  const msg = err instanceof Error ? err.message : String(err);
  return (
    msg.includes("CHECK constraint failed") ||
    msg.includes("SQLITE_CONSTRAINT_CHECK") ||
    msg.includes("jfs_occ")
  );
}

async function handleInit(db: D1Database, request: Request): Promise<Response> {
  const sctx = openSession(db, request, true);
  const stmts = SCHEMA_STATEMENTS.map((sql) => sctx.session.prepare(sql));
  const results = await sctx.session.batch(stmts);
  recordMeta(sctx, results[results.length - 1]);
  return jsonResponse({ ok: true }, 200, responseHeaders(request, sctx));
}

async function handleGet(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as GetRequest;
  if (!isValidHex(body?.k)) {
    return jsonResponse({ error: "invalid key" }, 400);
  }
  const sctx = openSession(db, request);
  const res = await sctx.session
    .prepare("SELECT v, ver FROM jfs_kv WHERE k = ?")
    .bind(body.k)
    .all<{ v: string; ver: number }>();
  recordMeta(sctx, res);
  if (!res.results || res.results.length === 0) {
    return jsonResponse({ found: false, ver: 0 }, 200, responseHeaders(request, sctx));
  }
  const row = res.results[0];
  return jsonResponse(
    { found: true, v: row.v, ver: Number(row.ver) },
    200,
    responseHeaders(request, sctx),
  );
}

async function handleGets(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as GetsRequest;
  if (!Array.isArray(body?.keys)) {
    return jsonResponse({ error: "invalid keys" }, 400);
  }
  const sctx = openSession(db, request);
  if (body.keys.length === 0) {
    return jsonResponse({ items: {} }, 200, responseHeaders(request, sctx));
  }
  const uniqueKeys: string[] = [];
  const seen = new Set<string>();
  for (const k of body.keys) {
    if (!isValidHex(k)) {
      return jsonResponse({ error: "invalid key" }, 400);
    }
    if (!seen.has(k)) {
      seen.add(k);
      uniqueKeys.push(k);
    }
  }

  const stmts: D1PreparedStatement[] = [];
  for (let i = 0; i < uniqueKeys.length; i += MAX_IN_PARAMS) {
    const chunk = uniqueKeys.slice(i, i + MAX_IN_PARAMS);
    const placeholders = chunk.map(() => "?").join(",");
    stmts.push(
      sctx.session
        .prepare(`SELECT k, v, ver FROM jfs_kv WHERE k IN (${placeholders})`)
        .bind(...chunk),
    );
  }
  const results = await sctx.session.batch<{ k: string; v: string; ver: number }>(stmts);
  recordMeta(sctx, results[results.length - 1]);

  const items: Record<string, { v: string; ver: number }> = {};
  for (const res of results) {
    for (const row of res.results ?? []) {
      items[row.k] = { v: row.v, ver: Number(row.ver) };
    }
  }
  return jsonResponse({ items }, 200, responseHeaders(request, sctx));
}

async function handleScan(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as ScanRequest;
  const begin = body?.begin ?? "";
  const end = body?.end ?? "";
  const after = body?.after ?? "";
  const keysOnly = Boolean(body?.keys_only);
  const rawLimit = typeof body?.limit === "number" && body.limit > 0 ? Math.floor(body.limit) : DEFAULT_SCAN_LIMIT;
  const limit = Math.min(rawLimit, MAX_SCAN_LIMIT);

  if (!isValidHex(begin, true) || !isValidHex(end, true) || !isValidHex(after, true)) {
    return jsonResponse({ error: "invalid range" }, 400);
  }

  const clauses: string[] = [];
  const params: unknown[] = [];
  if (after !== "") {
    clauses.push("k > ?");
    params.push(after);
  } else if (begin !== "") {
    clauses.push("k >= ?");
    params.push(begin);
  }
  if (end !== "") {
    clauses.push("k < ?");
    params.push(end);
  }

  const cols = keysOnly ? "k, ver" : "k, v, ver";
  const where = clauses.length > 0 ? `WHERE ${clauses.join(" AND ")}` : "";
  const sql = `SELECT ${cols} FROM jfs_kv ${where} ORDER BY k ASC LIMIT ?`;
  params.push(limit + 1);

  const sctx = openSession(db, request);
  const res = await sctx.session.prepare(sql).bind(...params).all<{ k: string; v?: string; ver: number }>();
  recordMeta(sctx, res);

  const rows = res.results ?? [];
  const hasMore = rows.length > limit;
  const slice = hasMore ? rows.slice(0, limit) : rows;
  const items = slice.map((r) =>
    keysOnly ? { k: r.k, ver: Number(r.ver) } : { k: r.k, v: r.v ?? "", ver: Number(r.ver) },
  );
  return jsonResponse({ items, has_more: hasMore }, 200, responseHeaders(request, sctx));
}

async function handleExist(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as ExistRequest;
  const begin = body?.begin ?? "";
  const end = body?.end ?? "";
  if (!isValidHex(begin, true) || !isValidHex(end, true)) {
    return jsonResponse({ error: "invalid range" }, 400);
  }

  const clauses: string[] = [];
  const params: unknown[] = [];
  if (begin !== "") {
    clauses.push("k >= ?");
    params.push(begin);
  }
  if (end !== "") {
    clauses.push("k < ?");
    params.push(end);
  }
  const where = clauses.length > 0 ? `WHERE ${clauses.join(" AND ")}` : "";
  const sql = `SELECT k, ver FROM jfs_kv ${where} ORDER BY k ASC LIMIT 1`;

  const sctx = openSession(db, request);
  const res = await sctx.session.prepare(sql).bind(...params).all<{ k: string; ver: number }>();
  recordMeta(sctx, res);
  if (!res.results || res.results.length === 0) {
    return jsonResponse({ exists: false }, 200, responseHeaders(request, sctx));
  }
  const row = res.results[0];
  return jsonResponse(
    { exists: true, k: row.k, ver: Number(row.ver) },
    200,
    responseHeaders(request, sctx),
  );
}

async function handleLookup(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as LookupRequest;
  const entryKey = body?.entry_key;
  const keyPrefix = body?.key_prefix ?? "";
  const wantAttr = body?.want_attr !== false;
  if (!isValidHex(entryKey) || !isValidHex(keyPrefix, true)) {
    return jsonResponse({ error: "invalid lookup request" }, 400);
  }

  const sctx = openSession(db, request);
  const entryRes = await sctx.session
    .prepare("SELECT v, ver FROM jfs_kv WHERE k = ?")
    .bind(entryKey)
    .all<{ v: string; ver: number }>();
  recordMeta(sctx, entryRes);
  if (!entryRes.results || entryRes.results.length === 0) {
    return jsonResponse({ found: false, entry_ver: 0 }, 200, responseHeaders(request, sctx));
  }
  const entryRow = entryRes.results[0];
  if (!wantAttr) {
    return jsonResponse(
      { found: true, entry: entryRow.v, entry_ver: Number(entryRow.ver) },
      200,
      responseHeaders(request, sctx),
    );
  }

  const inodeKey = inodeKeyHexFromEntryValue(entryRow.v, keyPrefix);
  if (!inodeKey) {
    return jsonResponse(
      { found: true, entry: entryRow.v, entry_ver: Number(entryRow.ver) },
      200,
      responseHeaders(request, sctx),
    );
  }

  const attrRes = await sctx.session
    .prepare("SELECT v, ver FROM jfs_kv WHERE k = ?")
    .bind(inodeKey)
    .all<{ v: string; ver: number }>();
  recordMeta(sctx, attrRes);
  const attrRow = attrRes.results?.[0];
  return jsonResponse(
    {
      found: true,
      entry: entryRow.v,
      entry_ver: Number(entryRow.ver),
      ...(attrRow ? { attr: attrRow.v, attr_ver: Number(attrRow.ver) } : {}),
    },
    200,
    responseHeaders(request, sctx),
  );
}

async function handleReaddir(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as ReaddirRequest;
  const begin = body?.begin ?? "";
  const end = body?.end ?? "";
  const keyPrefix = body?.key_prefix ?? "";
  const wantAttr = Boolean(body?.want_attr);
  const rawLimit = typeof body?.limit === "number" ? Math.floor(body.limit) : -1;

  if (!isValidHex(begin) || !isValidHex(end) || !isValidHex(keyPrefix, true)) {
    return jsonResponse({ error: "invalid readdir request" }, 400);
  }
  if (rawLimit === 0) {
    const sctx = openSession(db, request);
    return jsonResponse({ entries: [] }, 200, responseHeaders(request, sctx));
  }

  const sctx = openSession(db, request);
  const allRows: Array<{ k: string; v: string; ver: number }> = [];
  let cursor = "";
  const pageSize = MAX_SCAN_LIMIT;

  while (true) {
    const remaining = rawLimit > 0 ? rawLimit - allRows.length : pageSize;
    if (remaining <= 0) break;
    const fetchLimit = Math.min(remaining, pageSize);
    const sql =
      cursor === ""
        ? "SELECT k, v, ver FROM jfs_kv WHERE k >= ? AND k < ? ORDER BY k ASC LIMIT ?"
        : "SELECT k, v, ver FROM jfs_kv WHERE k > ? AND k < ? ORDER BY k ASC LIMIT ?";
    const res = await sctx.session
      .prepare(sql)
      .bind(cursor === "" ? begin : cursor, end, fetchLimit)
      .all<{ k: string; v: string; ver: number }>();
    recordMeta(sctx, res);
    const rows = res.results ?? [];
    allRows.push(...rows);
    if (rows.length < fetchLimit) {
      break;
    }
    cursor = rows[rows.length - 1].k;
  }

  if (!wantAttr || allRows.length === 0) {
    return jsonResponse(
      { entries: allRows.map((r) => ({ k: r.k, v: r.v, ver: Number(r.ver) })) },
      200,
      responseHeaders(request, sctx),
    );
  }

  const inodeKeyByEntryIndex: Array<string | null> = [];
  const uniqueInodeKeys: string[] = [];
  const seen = new Set<string>();
  for (const row of allRows) {
    const ik = inodeKeyHexFromEntryValue(row.v, keyPrefix);
    inodeKeyByEntryIndex.push(ik);
    if (ik && !seen.has(ik)) {
      seen.add(ik);
      uniqueInodeKeys.push(ik);
    }
  }

  const attrMap = new Map<string, string>();
  if (uniqueInodeKeys.length > 0) {
    const stmts: D1PreparedStatement[] = [];
    for (let i = 0; i < uniqueInodeKeys.length; i += MAX_IN_PARAMS) {
      const chunk = uniqueInodeKeys.slice(i, i + MAX_IN_PARAMS);
      const placeholders = chunk.map(() => "?").join(",");
      stmts.push(
        sctx.session
          .prepare(`SELECT k, v FROM jfs_kv WHERE k IN (${placeholders})`)
          .bind(...chunk),
      );
    }
    const attrBatches = await sctx.session.batch<{ k: string; v: string }>(stmts);
    recordMeta(sctx, attrBatches[attrBatches.length - 1]);
    for (const batch of attrBatches) {
      for (const row of batch.results ?? []) {
        attrMap.set(row.k, row.v);
      }
    }
  }

  const entries = allRows.map((row, idx) => {
    const ik = inodeKeyByEntryIndex[idx];
    const attr = ik ? attrMap.get(ik) : undefined;
    return {
      k: row.k,
      v: row.v,
      ver: Number(row.ver),
      ...(attr !== undefined ? { attr } : {}),
    };
  });
  return jsonResponse({ entries }, 200, responseHeaders(request, sctx));
}

async function handleTxn(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json()) as TxnRequest;
  if (!Array.isArray(body?.ops)) {
    return jsonResponse({ error: "invalid ops" }, 400);
  }
  const observed = Array.isArray(body.observed) ? body.observed : [];

  // Deduplicate observed checks while validating exactness.
  const absentKeys: string[] = [];
  const expectedPresent: Array<{ k: string; ver: number }> = [];
  const seenObserved = new Map<string, number>();

  for (const item of observed) {
    if (!isValidHex(item?.k) || typeof item?.ver !== "number" || !Number.isInteger(item.ver) || item.ver < 0) {
      return jsonResponse({ error: "invalid observed item" }, 400);
    }
    const prev = seenObserved.get(item.k);
    if (prev !== undefined) {
      if (prev !== item.ver) {
        return jsonResponse({ error: "conflict" }, 409);
      }
      continue;
    }
    seenObserved.set(item.k, item.ver);
    if (item.ver === 0) {
      absentKeys.push(item.k);
    } else {
      expectedPresent.push({ k: item.k, ver: item.ver });
    }
  }

  // Collapse operations by key (last write wins if caller emitted duplicates).
  const finalOps = new Map<string, string | null>();
  for (const op of body.ops) {
    if (!isValidHex(op?.k)) {
      return jsonResponse({ error: "invalid op key" }, 400);
    }
    if (op.op === "set") {
      if (typeof op.v !== "string") {
        return jsonResponse({ error: "invalid set value" }, 400);
      }
      finalOps.set(op.k, op.v);
    } else if (op.op === "del") {
      finalOps.set(op.k, null);
    } else {
      return jsonResponse({ error: "invalid op type" }, 400);
    }
  }

  const sets: Array<{ k: string; v: string }> = [];
  const dels: string[] = [];
  for (const [k, v] of finalOps.entries()) {
    if (v === null) {
      dels.push(k);
    } else {
      sets.push({ k, v });
    }
  }

  const sctx = openSession(db, request, true);
  if (sets.length === 0 && dels.length === 0) {
    return jsonResponse({ ok: true }, 200, responseHeaders(request, sctx));
  }

  const stmts: D1PreparedStatement[] = [];

  // 1. OCC checks for absent keys (must not exist).
  for (let i = 0; i < absentKeys.length; i += MAX_IN_PARAMS) {
    const chunk = absentKeys.slice(i, i + MAX_IN_PARAMS);
    const placeholders = chunk.map(() => "?").join(",");
    stmts.push(
      sctx.session
        .prepare(`INSERT INTO jfs_occ (id) SELECT 1 FROM jfs_kv WHERE k IN (${placeholders}) LIMIT 1`)
        .bind(...chunk),
    );
  }

  // 2. OCC checks for present keys (each scalar subquery uses primary-key B-tree seek).
  for (let i = 0; i < expectedPresent.length; i += MAX_VER_CHECKS_PER_STMT) {
    const chunk = expectedPresent.slice(i, i + MAX_VER_CHECKS_PER_STMT);
    const terms = chunk.map(() => "(SELECT COUNT(*) FROM jfs_kv WHERE k = ? AND ver = ?)").join(" + ");
    const params: unknown[] = [];
    for (const item of chunk) {
      params.push(item.k, item.ver);
    }
    params.push(chunk.length);
    stmts.push(
      sctx.session
        .prepare(`INSERT INTO jfs_occ (id) SELECT 1 WHERE (${terms}) != ?`)
        .bind(...params),
    );
  }

  // 3. Upserts (incrementing `ver` on update).
  for (let i = 0; i < sets.length; i += MAX_UPSERT_ROWS_PER_STMT) {
    const chunk = sets.slice(i, i + MAX_UPSERT_ROWS_PER_STMT);
    const values = chunk.map(() => "(?, ?, 1)").join(",");
    const params: unknown[] = [];
    for (const item of chunk) {
      params.push(item.k, item.v);
    }
    stmts.push(
      sctx.session
        .prepare(
          `INSERT INTO jfs_kv (k, v, ver) VALUES ${values} ON CONFLICT(k) DO UPDATE SET v = excluded.v, ver = ver + 1`,
        )
        .bind(...params),
    );
  }

  // 4. Deletes.
  for (let i = 0; i < dels.length; i += MAX_IN_PARAMS) {
    const chunk = dels.slice(i, i + MAX_IN_PARAMS);
    const placeholders = chunk.map(() => "?").join(",");
    stmts.push(
      sctx.session
        .prepare(`DELETE FROM jfs_kv WHERE k IN (${placeholders})`)
        .bind(...chunk),
    );
  }

  try {
    const results = await sctx.session.batch(stmts);
    recordMeta(sctx, results[results.length - 1]);
    return jsonResponse({ ok: true }, 200, responseHeaders(request, sctx));
  } catch (err) {
    if (isOccConflictError(err)) {
      return jsonResponse({ error: "conflict" }, 409, responseHeaders(request, sctx));
    }
    const message = err instanceof Error ? err.message : String(err);
    return jsonResponse({ error: message }, 500, responseHeaders(request, sctx));
  }
}

async function handleReset(db: D1Database, request: Request): Promise<Response> {
  const body = (await request.json().catch(() => ({}))) as ResetRequest;
  const begin = body?.begin ?? "";
  const end = body?.end ?? "";
  if (!isValidHex(begin, true) || !isValidHex(end, true)) {
    return jsonResponse({ error: "invalid range" }, 400);
  }
  const sctx = openSession(db, request, true);
  let res: D1Result;
  if (begin === "" && end === "") {
    res = await sctx.session.prepare("DELETE FROM jfs_kv").run();
  } else if (begin !== "" && end !== "") {
    res = await sctx.session.prepare("DELETE FROM jfs_kv WHERE k >= ? AND k < ?").bind(begin, end).run();
  } else if (begin !== "") {
    res = await sctx.session.prepare("DELETE FROM jfs_kv WHERE k >= ?").bind(begin).run();
  } else {
    res = await sctx.session.prepare("DELETE FROM jfs_kv WHERE k < ?").bind(end).run();
  }
  recordMeta(sctx, res);
  return jsonResponse({ ok: true }, 200, responseHeaders(request, sctx));
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    const { db, opPath, alias } = resolveDatabase(url.pathname, env);

    // Every route, including /health, requires the bearer token.
    const authErr = await authorize(request, env);
    if (authErr) return authErr;

    if (request.method === "GET" && opPath === "/health") {
      const cf = (request as Request & { cf?: { colo?: string } }).cf;
      return jsonResponse({
        ok: db !== null,
        db: alias,
        colo: cf?.colo ?? "local",
        sessions_api: Boolean(db && typeof db.withSession === "function"),
      });
    }

    if (!db) {
      return jsonResponse({ error: `database binding not found for '${alias}'` }, 404);
    }

    if (request.method !== "POST") {
      return jsonResponse({ error: "method not allowed" }, 405);
    }

    // Time spent inside the Worker on D1 (Date.now() advances across I/O in Workers),
    // so clients can split their round trip into network and D1 time.
    const started = Date.now();
    const response = await dispatch(db, request, opPath);
    response.headers.set("x-worker-ms", String(Date.now() - started));
    return response;
  },
};

async function dispatch(db: D1Database, request: Request, opPath: string): Promise<Response> {
    try {
      switch (opPath) {
        case "/v1/init":
          return await handleInit(db, request);
        case "/v1/get":
          return await handleGet(db, request);
        case "/v1/gets":
          return await handleGets(db, request);
        case "/v1/scan":
          return await handleScan(db, request);
        case "/v1/exist":
          return await handleExist(db, request);
        case "/v1/lookup":
          return await handleLookup(db, request);
        case "/v1/readdir":
          return await handleReaddir(db, request);
        case "/v1/txn":
          return await handleTxn(db, request);
        case "/v1/reset":
          return await handleReset(db, request);
        default:
          return jsonResponse({ error: "not found" }, 404);
      }
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      return jsonResponse({ error: message }, 500);
    }
}
