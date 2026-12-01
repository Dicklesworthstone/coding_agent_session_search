import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import test from 'node:test';
import vm from 'node:vm';

// Run the shipped dashboard against real SQLite while controlling the archive
// lifecycle and counting requests for public files outside the selected export.
test('an open archive owns its totals and UTC activity timeline', async t => {
  const db = new DatabaseSync(':memory:');
  t.after(() => db.close());
  db.exec(`
    CREATE TABLE conversations(id INTEGER PRIMARY KEY, agent TEXT, workspace TEXT,
                               started_at INTEGER, title TEXT);
    CREATE TABLE messages(id INTEGER PRIMARY KEY, conversation_id INTEGER, created_at INTEGER,
                          role TEXT, content TEXT);
    INSERT INTO conversations VALUES (1, 'codex', '/selected', 1, 'Session A'),
                                     (2, 'codex', '/selected', 2, 'Session B');
  `);
  const put = db.prepare("INSERT INTO messages(conversation_id,created_at,role,content) VALUES(?,?,'user','text')");
  for (const [id, stamp] of [[1, '2020-12-31'], [1, '2021-01-01'], [1, '2021-01-01'],
                              [2, '2021-01-01'], [2, '2021-01-04'], [2, null]]) {
    put.run(id, stamp === null ? null : Date.parse(stamp));
  }
  let requests = 0;
  const context = vm.createContext({
    console, fetch() { requests++; throw Error('untrusted public sidecar'); },
  });
  const api = {
    isDatabaseReady: () => true,
    queryValue: sql => Object.values(db.prepare(sql).get())[0],
    queryOne: sql => db.prepare(sql).get(),
    queryAll: sql => db.prepare(sql).all(),
  };
  const adapter = new vm.SyntheticModule(Object.keys(api), function () {
    for (const [name, fn] of Object.entries(api)) this.setExport(name, fn);
  }, { context });
  const module = new vm.SourceTextModule(
    readFileSync(new URL('../../src/pages_assets/stats.js', import.meta.url), 'utf8'),
    { context },
  );
  await module.link(specifier => {
    assert.equal(specifier, './database.js');
    return adapter;
  });
  await module.evaluate();
  const { loadAnalytics, clearStatsCache } = module.namespace;
  const result = await loadAnalytics();
  assert.equal(requests, 0);
  assert.equal(result.statistics.total_messages, 6);
  assert.deepEqual(JSON.parse(JSON.stringify(result.timeline)), {
    daily: [
      { date: '2020-12-31', messages: 1, conversations: 1 },
      { date: '2021-01-01', messages: 3, conversations: 2 },
      { date: '2021-01-04', messages: 1, conversations: 1 },
    ],
    weekly: [
      { week: '2020-W53', messages: 4, conversations: 2 },
      { week: '2021-W01', messages: 1, conversations: 1 },
    ],
    monthly: [
      { month: '2020-12', messages: 1, conversations: 1 },
      { month: '2021-01', messages: 4, conversations: 2 },
    ],
    by_agent: {},
  });
  assert.equal(await loadAnalytics(), result);
  clearStatsCache();
  db.exec('DELETE FROM messages');
  const empty = await loadAnalytics();
  assert.equal(empty.statistics.total_messages, 0);
  for (const grain of ['daily', 'weekly', 'monthly']) assert.equal(empty.timeline[grain].length, 0);
  assert.equal(requests, 0);
});
