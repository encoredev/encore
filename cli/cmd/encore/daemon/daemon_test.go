package daemon

import (
	"context"
	"database/sql"
	"path/filepath"
	"sync"
	"testing"

	"google.golang.org/protobuf/types/known/timestamppb"

	"encr.dev/cli/daemon/engine/trace2"
	"encr.dev/cli/daemon/engine/trace2/sqlite"
	tracepb2 "encr.dev/proto/encore/engine/trace2"
)

// Apps upload traces from many requests at once, and every upload must be stored.
func TestEncoreDBStoresConcurrentTraceUploads(t *testing.T) {
	db, err := (&Daemon{}).openEncoreDB(filepath.Join(t.TempDir(), "encore.db"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	store := sqlite.New(db)

	const writers, uploads = 8, 50
	meta := &trace2.Meta{AppID: "app"}
	var wg sync.WaitGroup
	for w := range writers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for u := range uploads {
				traceID := &tracepb2.TraceID{High: uint64(w + 1), Low: uint64(u + 1)}
				if err := store.WriteEvents(context.Background(), meta, requestEvents(traceID)); err != nil {
					t.Errorf("upload %d/%d: %v", w, u, err)
				}
			}
		}()
	}
	wg.Wait()

	var stored int
	if err := db.QueryRow("SELECT COUNT(*) FROM trace_span_index WHERE has_response").Scan(&stored); err != nil {
		t.Fatal(err)
	}
	if stored != writers*uploads {
		t.Errorf("%d complete spans stored, want %d", stored, writers*uploads)
	}
}

// encoreV2Schema is what Encore v2's daemon creates in the encore.db it shares
// with this daemon, before this daemon has ever run: this daemon's app and
// namespace tables, recorded in a version table of its own.
const encoreV2Schema = `
CREATE TABLE encore_schema_migrations (version INTEGER NOT NULL, dirty BOOLEAN NOT NULL);
CREATE TABLE IF NOT EXISTS app (
    root TEXT PRIMARY KEY,
    local_id TEXT NOT NULL,
    platform_id TEXT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS namespace (
    id TEXT PRIMARY KEY,
    app_id TEXT NOT NULL,
    name TEXT NOT NULL,
    active BOOL NOT NULL DEFAULT FALSE,
    created_at TIMESTAMP NOT NULL,
    last_active_at TIMESTAMP NULL,
    UNIQUE (app_id, name)
);
CREATE UNIQUE INDEX IF NOT EXISTS active_namespace ON namespace (app_id) WHERE active = true;
`

// The daemon starts on an encore.db Encore v2's daemon created first, as on a
// CI machine that installs Encore v2 to run an Encore v1 app's commands.
func TestEncoreDBOpensDatabaseCreatedByEncoreV2(t *testing.T) {
	path := filepath.Join(t.TempDir(), "encore.db")
	execSQL(t, path, encoreV2Schema)
	openEncoreDB(t, path)
}

// The daemon starts on an encore.db an earlier daemon failed to migrate after
// Encore v2's daemon created it: its first migration applied, its namespace
// migration rolled back and left dirty.
func TestEncoreDBRecoversFromFailedMigrationOnEncoreV2Database(t *testing.T) {
	first, err := dbMigrations.ReadFile("migrations/1_initial_schema.up.sql")
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "encore.db")
	execSQL(t, path, encoreV2Schema+string(first)+`
CREATE TABLE schema_migrations (version uint64, dirty bool);
CREATE UNIQUE INDEX version_unique ON schema_migrations (version);
INSERT INTO schema_migrations (version, dirty) VALUES (2, true);
`)
	openEncoreDB(t, path)
}

// openEncoreDB opens the encore.db at path as the daemon does, migrating it,
// and checks the namespace table works.
func openEncoreDB(t *testing.T, path string) {
	t.Helper()
	db, err := (&Daemon{}).openEncoreDB(path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	if _, err := db.Exec(`INSERT INTO namespace (id, app_id, name, active, created_at) VALUES ('1', 'app', 'default', true, '2026-01-01')`); err != nil {
		t.Fatal(err)
	}
}

func execSQL(t *testing.T, path, query string) {
	t.Helper()
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = db.Close() }()
	if _, err := db.Exec(query); err != nil {
		t.Fatal(err)
	}
}

// An upload of ten request spans, each with its start and end event.
func BenchmarkEncoreDBTraceUpload(b *testing.B) {
	db, err := (&Daemon{}).openEncoreDB(filepath.Join(b.TempDir(), "encore.db"))
	if err != nil {
		b.Fatal(err)
	}
	b.Cleanup(func() { _ = db.Close() })
	store := sqlite.New(db)
	meta := &trace2.Meta{AppID: "app"}

	var n uint64
	for b.Loop() {
		n++
		var events []*tracepb2.TraceEvent
		for span := range uint64(10) {
			for _, ev := range requestEvents(&tracepb2.TraceID{Low: n}) {
				ev.SpanId = span + 1
				events = append(events, ev)
			}
		}
		if err := store.WriteEvents(context.Background(), meta, events); err != nil {
			b.Fatal(err)
		}
	}
}

// requestEvents is the upload for one request: its span's start and end.
func requestEvents(traceID *tracepb2.TraceID) []*tracepb2.TraceEvent {
	return []*tracepb2.TraceEvent{
		{TraceId: traceID, SpanId: 1, EventTime: timestamppb.Now(), Event: &tracepb2.TraceEvent_SpanStart{SpanStart: &tracepb2.SpanStart{
			Data: &tracepb2.SpanStart_Request{Request: &tracepb2.RequestSpanStart{ServiceName: "users", EndpointName: "Get"}}}}},
		{TraceId: traceID, SpanId: 1, EventTime: timestamppb.Now(), Event: &tracepb2.TraceEvent_SpanEnd{SpanEnd: &tracepb2.SpanEnd{
			DurationNanos: 1000, Data: &tracepb2.SpanEnd_Request{Request: &tracepb2.RequestSpanEnd{}}}}},
	}
}
