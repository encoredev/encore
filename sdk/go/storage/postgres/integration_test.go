package postgres

// Queries against a real server, through the runtime. They run when
// ENCORE_GO_POSTGRES_TEST_HOST names one ("127.0.0.1:5432"), with the user
// postgres and the password encore-test, as the Python SDK's do:
//
//	docker run --rm -d -p 127.0.0.1:5432:5432 -e POSTGRES_PASSWORD=encore-test postgres:17
//	ENCORE_GO_POSTGRES_TEST_HOST=127.0.0.1:5432 go test ./storage/postgres

import (
	"context"
	"errors"
	"fmt"
	"math/rand/v2"
	"net/url"
	"os"
	"sync"
	"testing"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testruntime"
	"sdk.encore.dev/v2/storage/postgres/sqlerr"
)

const testHostEnv = "ENCORE_GO_POSTGRES_TEST_HOST"

func TestMain(m *testing.M) {
	if host := os.Getenv(testHostEnv); host != "" {
		testruntime.Set(testruntime.Object{
			"environment": testruntime.Object{
				"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
				"env_type": "development", "cloud": "local",
			},
			"deployment": testruntime.Object{
				"deploy_id":       "test-deploy",
				"hosted_services": []testruntime.Object{{"name": "svc"}},
			},
			"infra": testruntime.Object{
				"resources": testruntime.Object{"sql_clusters": []testruntime.Object{{
					"rid":     "cluster",
					"servers": []testruntime.Object{{"rid": "server", "host": host, "kind": "primary"}},
					"databases": []testruntime.Object{{
						"rid": "db", "encore_name": "postgres-tests", "cloud_name": "postgres",
						"conn_pools": []testruntime.Object{{"role_rid": "role", "max_connections": 4}},
					}},
				}}},
				"credentials": testruntime.Object{"sql_roles": []testruntime.Object{{
					"rid":      "role",
					"username": "postgres",
					"password": testruntime.Object{"source": testruntime.Object{"embedded": []byte("encore-test")}},
				}}},
			},
		})
	}
	os.Exit(m.Run())
}

// testDB is the server's database, with a schema of the test's own, which
// it returns. Skips the test without a server.
func testDB(t *testing.T) (*Database, string) {
	t.Helper()
	if os.Getenv(testHostEnv) == "" {
		t.Skipf("set %s to run against a Postgres server", testHostEnv)
	}
	db := Named("postgres-tests")
	schema := fmt.Sprintf("go_%d", rand.Uint64())
	ctx := context.Background()
	if _, err := db.Exec(ctx, "CREATE SCHEMA "+schema); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if _, err := db.Exec(ctx, "DROP SCHEMA "+schema+" CASCADE"); err != nil {
			t.Error(err)
		}
	})
	return db, schema
}

func TestValuesRoundTrip(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TYPE "+s+".mood AS ENUM ('happy', 'sad')")
	mustExec(t, db, "CREATE TABLE "+s+`.items (
		id int PRIMARY KEY, name text, ok bool, at timestamptz, uid uuid,
		data bytea, price numeric, doc jsonb, mood `+s+`.mood, tags int[], note text)`)

	at := time.Date(2026, 10, 18, 12, 30, 0, 0, time.UTC)
	var nilNote *string
	res, err := db.Exec(ctx, "INSERT INTO "+s+".items VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
		1, "widget", true, at, "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
		[]byte{0, 1, 2}, "12.50", map[string]any{"a": 1}, "happy", []int32{1, 2, 3}, nilNote)
	if err != nil {
		t.Fatal(err)
	}
	if n := res.RowsAffected(); n != 1 {
		t.Errorf("RowsAffected = %d, want 1", n)
	}

	var (
		id    int
		name  string
		ok    bool
		gotAt time.Time
		uid   string
		data  []byte
		price string
		doc   map[string]any
		mood  string
		tags  []int32
		note  *string
	)
	err = db.QueryRow(ctx, "SELECT id, name, ok, at, uid, data, price, doc, mood, tags, note FROM "+s+".items WHERE id = $1", 1).
		Scan(&id, &name, &ok, &gotAt, &uid, &data, &price, &doc, &mood, &tags, &note)
	if err != nil {
		t.Fatal(err)
	}
	if id != 1 || name != "widget" || !ok || !gotAt.Equal(at) || uid != "6ba7b810-9dad-11d1-80b4-00c04fd430c8" ||
		string(data) != "\x00\x01\x02" || price != "12.50" || doc["a"] != float64(1) || mood != "happy" ||
		len(tags) != 3 || tags[2] != 3 || note != nil {
		t.Errorf("scanned %v %q %v %v %q %v %q %v %q %v %v", id, name, ok, gotAt, uid, data, price, doc, mood, tags, note)
	}
}

// Empty strings and byte slices are values, not NULL.
func TestEmptyValues(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".empty (name text NOT NULL, data bytea NOT NULL)")
	if _, err := db.Exec(ctx, "INSERT INTO "+s+".empty VALUES ($1, $2)", "", []byte{}); err != nil {
		t.Fatal(err)
	}
	var name *string
	var data []byte
	if err := db.QueryRow(ctx, "SELECT name, data FROM "+s+".empty").Scan(&name, &data); err != nil {
		t.Fatal(err)
	}
	if name == nil || *name != "" || data == nil || len(data) != 0 {
		t.Errorf("scanned %v %v, want an empty string and bytes", name, data)
	}
}

func TestRowsSpanBatches(t *testing.T) {
	db, _ := testDB(t)
	rows, err := db.Query(context.Background(), "SELECT n, 'row ' || n FROM generate_series(1, $1::int) n", 1000)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	want := 0
	for rows.Next() {
		want++
		var n int
		var label string
		if err := rows.Scan(&n, &label); err != nil {
			t.Fatal(err)
		}
		if n != want || label != fmt.Sprintf("row %d", want) {
			t.Fatalf("row %d = %d, %q", want, n, label)
		}
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	if want != 1000 {
		t.Errorf("read %d rows, want 1000", want)
	}
}

func TestRowsAvailableBeforeQueryFinishes(t *testing.T) {
	db, _ := testDB(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	// Hold up row 17 until we've read the first row. The first 16 rows
	// fill the server's output buffer but fit in one runtime batch.
	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	key := rand.Int64()
	if _, err := tx.Exec(ctx, "SELECT pg_advisory_xact_lock($1::bigint)", key); err != nil {
		t.Fatal(err)
	}
	rows, err := db.Query(ctx, `SELECT n, repeat('x', 1024),
		CASE WHEN n = 17 THEN pg_advisory_xact_lock($1::bigint) END
		FROM generate_series(1, 32) n`, key)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	read := 0
	for rows.Next() {
		read++
		var n int
		if err := rows.Scan(&n, nil, nil); err != nil {
			t.Fatal(err)
		}
		if n != read {
			t.Fatalf("row %d = %d", read, n)
		}
		if read == 1 {
			if err := tx.Rollback(); err != nil {
				t.Fatal(err)
			}
		}
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
	if read != 32 {
		t.Errorf("read %d rows, want 32", read)
	}
}

func TestClosingRowsEarlyFreesTheConnection(t *testing.T) {
	db, _ := testDB(t)
	ctx := context.Background()
	// More times than the pool has connections.
	for i := 0; i < 10; i++ {
		rows, err := db.Query(ctx, "SELECT n FROM generate_series(1, 10000) n")
		if err != nil {
			t.Fatal(err)
		}
		if !rows.Next() {
			t.Fatal(rows.Err())
		}
		rows.Close()
	}
	var one int
	if err := db.QueryRow(ctx, "SELECT 1").Scan(&one); err != nil || one != 1 {
		t.Fatal(one, err)
	}
}

func TestNoRows(t *testing.T) {
	db, _ := testDB(t)
	var n int
	err := db.QueryRow(context.Background(), "SELECT 1 WHERE false").Scan(&n)
	if !errors.Is(err, ErrNoRows) {
		t.Errorf("Scan = %v, want ErrNoRows", err)
	}
}

func TestServerErrors(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".users (email text CONSTRAINT users_email UNIQUE)")
	mustExec(t, db, "INSERT INTO "+s+".users VALUES ('a@example.com')")

	_, err := db.Exec(ctx, "INSERT INTO "+s+".users VALUES ($1)", "a@example.com")
	var pgErr *Error
	if sqlState(err) != "23505" || !errors.As(err, &pgErr) || ErrCode(err) != sqlerr.UniqueViolation ||
		pgErr.ConstraintName != "users_email" || pgErr.TableName != "users" || pgErr.SchemaName != s ||
		pgErr.Detail != "Key (email)=(a@example.com) already exists." {
		t.Errorf("duplicate insert = %v (%v), %#v", err, sqlState(err), pgErr)
	}
	// A function that doesn't exist comes with the server's hint.
	if _, err := db.Exec(ctx, "SELECT "+s+".nope(1)"); sqlState(err) != "42883" || !errors.As(err, &pgErr) || pgErr.Hint == "" {
		t.Errorf("unknown function = %v (%v), %#v", err, sqlState(err), pgErr)
	}

	if _, err := db.Exec(ctx, "SELEC 1"); sqlState(err) != "42601" || ErrCode(err) != sqlerr.Other {
		t.Errorf("syntax error = %v (%v)", err, sqlState(err))
	}
	if _, err := db.Query(ctx, "SELECT $1::int", "nope"); sqlState(err) != "22P02" {
		t.Errorf("bad input = %v (%v)", err, sqlState(err))
	}
	// The caller's mistake, which the server never sees.
	if _, err := db.Exec(ctx, "SELECT $1::int", 1, 2); err == nil || sqlState(err) != "" {
		t.Errorf("too many arguments = %v (%v)", err, sqlState(err))
	}
	// The connections the failures were on still work.
	var one int
	if err := db.QueryRow(ctx, "SELECT 1").Scan(&one); err != nil || one != 1 {
		t.Fatal(one, err)
	}
}

func TestScanErrors(t *testing.T) {
	db, _ := testDB(t)
	ctx := context.Background()
	var n int
	if err := db.QueryRow(ctx, "SELECT 1, 2").Scan(&n); err == nil || sqlState(err) != "" {
		t.Errorf("too few destinations = %v (%v)", err, sqlState(err))
	}
	var b bool
	if err := db.QueryRow(ctx, "SELECT 'text'").Scan(&b); err == nil || sqlState(err) != "" {
		t.Errorf("wrong type = %v (%v)", err, sqlState(err))
	}
	var skipped, kept int
	if err := db.QueryRow(ctx, "SELECT 1, 2").Scan(nil, &kept); err != nil || kept != 2 || skipped != 0 {
		t.Errorf("nil destination = %v, %d", err, kept)
	}
}

func TestTransactions(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".log (msg text)")

	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ($1)", "rolled back"); err != nil {
		t.Fatal(err)
	}
	if err := tx.Rollback(); err != nil {
		t.Fatal(err)
	}

	tx, err = db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ($1)", "committed"); err != nil {
		t.Fatal(err)
	}
	// Seen inside the transaction, not outside it yet.
	var inside, outside int
	if err := tx.QueryRow(ctx, "SELECT count(*) FROM "+s+".log").Scan(&inside); err != nil {
		t.Fatal(err)
	}
	if err := db.QueryRow(ctx, "SELECT count(*) FROM "+s+".log").Scan(&outside); err != nil {
		t.Fatal(err)
	}
	if inside != 1 || outside != 0 {
		t.Errorf("inside %d, outside %d; want 1, 0", inside, outside)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}

	var msgs []string
	rows, err := db.Query(ctx, "SELECT msg FROM "+s+".log")
	if err != nil {
		t.Fatal(err)
	}
	for rows.Next() {
		var m string
		if err := rows.Scan(&m); err != nil {
			t.Fatal(err)
		}
		msgs = append(msgs, m)
	}
	if len(msgs) != 1 || msgs[0] != "committed" {
		t.Errorf("rows = %q", msgs)
	}

	if _, err := tx.Exec(ctx, "SELECT 1"); !errors.Is(err, errTxDone) {
		t.Errorf("Exec after Commit = %v", err)
	}
	if err := tx.Commit(); !errors.Is(err, errTxDone) {
		t.Errorf("second Commit = %v", err)
	}
}

// isReadOnlyRefusal reports whether err is a write a read-only session
// refused: read_only_sql_transaction.
func isReadOnlyRefusal(err error) bool {
	pgErr := (*Error)(nil)
	return errors.As(err, &pgErr) && pgErr.DatabaseCode == "25006" && ErrCode(err) == sqlerr.ReadOnlyTransaction
}

// A read-only handle reads, and refuses writes: in a statement, and in a
// transaction it begins.
func TestReadOnlyRefsRefuseWrites(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".log (msg text)")
	mustExec(t, db, "INSERT INTO "+s+".log VALUES ('written')")

	for _, ref := range []DatabaseRef{db.Read(), db.ReadPrimary()} {
		var n int
		if err := ref.QueryRow(ctx, "SELECT count(*) FROM "+s+".log").Scan(&n); err != nil || n != 1 {
			t.Errorf("read = %d, %v", n, err)
		}
		_, err := ref.Exec(ctx, "INSERT INTO "+s+".log VALUES ('refused')")
		if !isReadOnlyRefusal(err) {
			t.Errorf("write = %v, want read_only_sql_transaction", err)
		}
		tx, err := ref.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := tx.Exec(ctx, "DELETE FROM "+s+".log"); !isReadOnlyRefusal(err) {
			t.Errorf("a read-only handle's transaction's write = %v, want read_only_sql_transaction", err)
		}
		_ = tx.Rollback()
	}
	// A read-write handle's transaction made read-only refuses writes too.
	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, "SET TRANSACTION READ ONLY"); err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ('refused')"); !isReadOnlyRefusal(err) {
		t.Errorf("a read-only transaction's write = %v, want read_only_sql_transaction", err)
	}
	_ = tx.Rollback()
	// The read-write handles still write.
	for _, ref := range []DatabaseRef{db.Write(), db.Admin()} {
		if _, err := ref.Exec(ctx, "INSERT INTO "+s+".log VALUES ('written')"); err != nil {
			t.Errorf("write = %v", err)
		}
	}
}

// Read and write handles share the database's connections: one a read
// handle made read-only is made read-write again for a write handle.
func TestWriteRefsWriteOnConnectionsReadRefsUsed(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".log (msg text)")
	pid := func(ref DatabaseRef) int {
		var pid int
		if err := ref.QueryRow(ctx, "SELECT pg_backend_pid()").Scan(&pid); err != nil {
			t.Fatal(err)
		}
		return pid
	}

	// Sample the pool's four possible sessions up front. With three
	// connections, three checkouts per iteration can keep picking the
	// same distinct sessions for the read and the write.
	readPids := map[int]bool{}
	for range 4 {
		readPids[pid(db.Read())] = true
	}
	if _, err := db.Read().Exec(ctx, "INSERT INTO "+s+".log VALUES ('refused')"); !isReadOnlyRefusal(err) {
		t.Fatalf("read handle's write = %v, want read_only_sql_transaction", err)
	}
	for range 20 {
		// The connection a write runs on: the server has one per session.
		tx, err := db.Write().Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		var writePid int
		if err := tx.QueryRow(ctx, "SELECT pg_backend_pid()").Scan(&writePid); err != nil {
			t.Fatal(err)
		}
		if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ('written')"); err != nil {
			t.Fatalf("write handle's write = %v", err)
		}
		if err := tx.Commit(); err != nil {
			t.Fatal(err)
		}
		if readPids[writePid] {
			return
		}
	}
	t.Fatal("no write ran on a connection a read handle had used")
}

// Freeing a transaction rolls it back at once, though a statement prepared
// in it has not run: the statement does not keep it open.
func TestFreeingATransactionEndsItsStatements(t *testing.T) {
	db, _ := testDB(t)
	ctx := context.Background()
	pool, err := db.open(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	tx, err := pool.Begin(ctx, sdkcore.PostgresReadWrite, sdkcore.PostgresTxOptions{}, nil)
	if err != nil {
		t.Fatal(err)
	}
	lock, _, err := tx.Prepare(ctx, "SELECT pg_advisory_xact_lock(4313484370)")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := lock.Exec(ctx, emptyParams); err != nil {
		t.Fatal(err)
	}
	stmt, _, err := tx.Prepare(ctx, "SELECT 1")
	if err != nil {
		t.Fatal(err)
	}
	tx.Free()

	// The transaction's lock is released.
	deadline := time.Now().Add(5 * time.Second)
	for {
		var got bool
		if err := db.QueryRow(ctx, "SELECT pg_try_advisory_xact_lock(4313484370)").Scan(&got); err != nil {
			t.Fatal(err)
		}
		if got {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("the freed transaction still holds its lock")
		}
		time.Sleep(10 * time.Millisecond)
	}
	if _, err := stmt.Exec(ctx, emptyParams); err == nil {
		t.Error("a statement of a freed transaction ran")
	}
}

// Ending a transaction closes the rows of its statements not yet read, rather
// than waiting for them to be.
func TestEndingATransactionClosesItsRows(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".log (msg text)")
	for _, commit := range []bool{true, false} {
		tx, err := db.Begin(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ($1)", fmt.Sprint(commit)); err != nil {
			t.Fatal(err)
		}
		// More than the connection buffers, read one row of.
		rows, err := tx.Query(ctx, "SELECT repeat('x', 100) FROM generate_series(1, 100000)")
		if err != nil {
			t.Fatal(err)
		}
		if !rows.Next() {
			t.Fatal(rows.Err())
		}

		done := make(chan error, 1)
		go func() {
			if commit {
				done <- tx.Commit()
			} else {
				done <- tx.Rollback()
			}
		}()
		select {
		case err := <-done:
			if err != nil {
				t.Fatalf("commit %v: %v", commit, err)
			}
		case <-time.After(10 * time.Second):
			t.Fatalf("commit %v: waited for the open rows", commit)
		}
		for rows.Next() {
		}
		if rows.Err() == nil {
			t.Errorf("commit %v: rows read on after the transaction ended", commit)
		}
	}
	var n int
	if err := db.QueryRow(ctx, "SELECT count(*) FROM "+s+".log WHERE msg = 'true'").Scan(&n); err != nil || n != 1 {
		t.Errorf("committed rows = %d, %v", n, err)
	}
	if err := db.QueryRow(ctx, "SELECT count(*) FROM "+s+".log WHERE msg = 'false'").Scan(&n); err != nil || n != 0 {
		t.Errorf("rolled back rows = %d, %v", n, err)
	}
}

func TestFailedTransactionStatement(t *testing.T) {
	db, _ := testDB(t)
	ctx := context.Background()
	tx, err := db.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	if _, err := tx.Exec(ctx, "SELECT 1/0"); sqlState(err) != "22012" {
		t.Errorf("division by zero = %v (%v)", err, sqlState(err))
	}
	if _, err := tx.Exec(ctx, "SELECT 1"); sqlState(err) != "25P02" || ErrCode(err) != sqlerr.TransactionFailed {
		t.Errorf("in a failed transaction = %v (%v)", err, sqlState(err))
	}
}

func TestCancellation(t *testing.T) {
	db, _ := testDB(t)
	ctx, cancel := context.WithTimeout(context.Background(), 200*time.Millisecond)
	defer cancel()
	start := time.Now()
	_, err := db.Exec(ctx, "SELECT pg_sleep(30)")
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("Exec = %v, want the deadline", err)
	}
	if d := time.Since(start); d > 10*time.Second {
		t.Errorf("returned after %v: the query was not cancelled", d)
	}

	// Rows read past their context's end. The rows are large, as the server
	// sends none before its output buffer fills.
	ctx, cancel = context.WithCancel(context.Background())
	rows, err := db.Query(ctx, slowRows)
	if err != nil {
		t.Fatal(err)
	}
	read := 0
	for rows.Next() {
		read++
		if read == 10 {
			cancel()
		}
	}
	if err := rows.Err(); !errors.Is(err, context.Canceled) {
		t.Errorf("rows after cancel = %v, read %d", err, read)
	}

	if _, err := db.Exec(context.Background(), "SELECT 1"); err != nil {
		t.Fatalf("a query after cancelled ones: %v", err)
	}
	ctx, cancel = context.WithCancel(context.Background())
	cancel()
	if _, err := db.Exec(ctx, "SELECT 1"); !errors.Is(err, context.Canceled) {
		t.Errorf("Exec with a done context = %v", err)
	}
}

// slowRows are a query's rows that come fast, then slowly.
const slowRows = "SELECT n, repeat('x', 1000), pg_sleep(CASE WHEN n > 300 THEN 30 ELSE 0 END) FROM generate_series(1, 1000) n"

// Closing rows before their end must not leave their connection running the
// statement, for the next query on it to wait behind.
func TestClosingSlowRowsEarly(t *testing.T) {
	db, _ := testDB(t)
	ctx := context.Background()
	start := time.Now()
	// More times than the pool has connections.
	for i := 0; i < 6; i++ {
		rows, err := db.Query(ctx, slowRows)
		if err != nil {
			t.Fatal(err)
		}
		if !rows.Next() {
			t.Fatal(rows.Err())
		}
		rows.Close()
	}
	var one int
	if err := db.QueryRow(ctx, "SELECT 1").Scan(&one); err != nil || one != 1 {
		t.Fatal(one, err)
	}
	if d := time.Since(start); d > 10*time.Second {
		t.Errorf("took %v: the closed rows' statements kept running", d)
	}
}

func TestConcurrentQueries(t *testing.T) {
	db, _ := testDB(t)
	var wg sync.WaitGroup
	errc := make(chan error, 32)
	for i := 0; i < 32; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			var n int
			if err := db.QueryRow(context.Background(), "SELECT $1::int * 2", i).Scan(&n); err != nil {
				errc <- err
			} else if n != i*2 {
				errc <- fmt.Errorf("got %d for %d", n, i)
			}
		}()
	}
	wg.Wait()
	close(errc)
	for err := range errc {
		t.Error(err)
	}
}

// emptyParams are the encoded parameters of a statement that has none.
var emptyParams = []byte{0, 0, 0, 0}

func mustExec(t *testing.T, db *Database, query string) {
	t.Helper()
	if _, err := db.Exec(context.Background(), query); err != nil {
		t.Fatalf("%s: %v", query, err)
	}
}

// A handle's connection string is the one for its access, which the runtime's
// proxy connects by (the URL's user): a read handle's read-only. The core's
// tests check what the proxy connects each to.
func TestRefConnectionStringsAreForTheirAccess(t *testing.T) {
	db, _ := testDB(t)
	refs := []struct {
		name    string
		connStr func() (string, error)
		user    string
	}{
		{"database", db.ConnectionString, "encore"},
		{"write", db.Write().ConnectionString, "encore"},
		{"admin", db.Admin().ConnectionString, "encore_admin"},
		{"read", db.Read().ConnectionString, "encore_read"},
		{"read primary", db.ReadPrimary().ConnectionString, "encore_read_primary"},
	}
	for _, ref := range refs {
		connStr, err := ref.connStr()
		if err != nil {
			t.Fatalf("%s: %v", ref.name, err)
		}
		u, err := url.Parse(connStr)
		if err != nil {
			t.Fatalf("%s: %v", ref.name, err)
		}
		if u.User.Username() != ref.user || u.Path != "/postgres-tests" {
			t.Errorf("%s: connection string %s, want the user %s for postgres-tests", ref.name, connStr, ref.user)
		}
	}
}

// BeginTx begins the transaction as its options say. A read handle's is
// read-only whatever they say.
func TestBeginTx(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".log (msg text)")
	show := func(tx *Tx, setting string) string {
		t.Helper()
		var v string
		if err := tx.QueryRow(ctx, "SHOW "+setting).Scan(&v); err != nil {
			t.Fatal(err)
		}
		return v
	}

	tx, err := db.BeginTx(ctx, TxOptions{Isolation: Serializable, ReadOnly: true, Deferrable: true})
	if err != nil {
		t.Fatal(err)
	}
	if got := show(tx, "transaction_isolation"); got != "serializable" {
		t.Errorf("isolation = %q", got)
	}
	if got := show(tx, "transaction_deferrable"); got != "on" {
		t.Errorf("deferrable = %q", got)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ('refused')"); !isReadOnlyRefusal(err) {
		t.Errorf("a read-only transaction's write = %v, want read_only_sql_transaction", err)
	}
	_ = tx.Rollback()

	for level, want := range map[IsolationLevel]string{
		DefaultIsolation: "read committed",
		ReadCommitted:    "read committed",
		RepeatableRead:   "repeatable read",
		Serializable:     "serializable",
	} {
		tx, err := db.Write().BeginTx(ctx, TxOptions{Isolation: level})
		if err != nil {
			t.Fatal(err)
		}
		if got := show(tx, "transaction_isolation"); got != want {
			t.Errorf("isolation %d = %q, want %q", level, got, want)
		}
		if got := show(tx, "transaction_read_only"); got != "off" {
			t.Errorf("isolation %d: read only = %q", level, got)
		}
		if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ('written')"); err != nil {
			t.Errorf("isolation %d: write = %v", level, err)
		}
		_ = tx.Rollback()
	}

	tx, err = db.Read().BeginTx(ctx, TxOptions{Isolation: RepeatableRead})
	if err != nil {
		t.Fatal(err)
	}
	if got := show(tx, "transaction_isolation"); got != "repeatable read" {
		t.Errorf("a read handle's isolation = %q", got)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO "+s+".log VALUES ('refused')"); !isReadOnlyRefusal(err) {
		t.Errorf("a read handle's transaction's write = %v, want read_only_sql_transaction", err)
	}
	_ = tx.Rollback()
}

// A query run before runs again after a schema change its connections did
// not see made, which the statement a connection kept no longer suits, and
// its rows decode by the table as it is now.
func TestQueriesRunOnAfterAnUnseenSchemaChange(t *testing.T) {
	db, s := testDB(t)
	ctx := context.Background()
	mustExec(t, db, "CREATE TABLE "+s+".items (id int)")
	mustExec(t, db, "INSERT INTO "+s+".items VALUES (1)")
	query := "SELECT * FROM " + s + ".items"
	var id int
	if err := db.QueryRow(ctx, query).Scan(&id); err != nil || id != 1 {
		t.Fatalf("before = %d, %v", id, err)
	}

	// Inside a DO block, as by a function or another client: the pool sees
	// no ALTER run.
	mustExec(t, db, "DO $$ BEGIN EXECUTE 'ALTER TABLE "+s+".items ADD COLUMN name text DEFAULT ''ada'''; END $$")

	for range 3 {
		var name string
		if err := db.QueryRow(ctx, query).Scan(&id, &name); err != nil || id != 1 || name != "ada" {
			t.Fatalf("after = %d %q, %v", id, name, err)
		}
	}
}
