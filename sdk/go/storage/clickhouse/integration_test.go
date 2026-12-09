package clickhouse

// Calls against a real server, through the runtime. They run when
// ENCORE_CLICKHOUSE_TEST_URL names one with a user that may create
// databases and users ("http://default:pw@127.0.0.1:8123"):
//
//	ENCORE_CLICKHOUSE_TEST_URL=http://default:pw@127.0.0.1:8123 go test ./storage/clickhouse
//
// The tests make a database and a read, write and admin user of their own,
// named ch_go_<random>, and drop them when done.

import (
	"context"
	"errors"
	"fmt"
	"io"
	"math/big"
	"math/rand/v2"
	"net/http"
	"net/netip"
	"net/url"
	"os"
	"runtime/pprof"
	"strings"
	"testing"
	"time"

	"sdk.encore.dev/v2/internal/testruntime"
)

const testURLEnv = "ENCORE_CLICKHOUSE_TEST_URL"

// testName is the database's, and its users' prefix, on the server.
var testName = fmt.Sprintf("ch_go_%d", rand.Uint32())

func TestMain(m *testing.M) {
	raw := os.Getenv(testURLEnv)
	if raw == "" {
		os.Exit(m.Run())
	}
	server, err := url.Parse(raw)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%s: %v\n", testURLEnv, err)
		os.Exit(1)
	}
	base := *server
	base.User = nil
	if err := setUp(); err != nil {
		fmt.Fprintf(os.Stderr, "set up the test database: %v\n", err)
		tearDown()
		os.Exit(1)
	}
	user := func(level string) testruntime.Object {
		return testruntime.Object{
			"rid":      level,
			"username": testName + "_" + level,
			"password": testruntime.Object{"source": testruntime.Object{"embedded": []byte("pw-" + level)}},
		}
	}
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
			"resources": testruntime.Object{"clickhouse_clusters": []testruntime.Object{{
				"rid":     "cluster",
				"servers": []testruntime.Object{{"rid": "server", "url": base.String(), "kind": "primary"}},
				"databases": []testruntime.Object{
					{
						"rid": "db", "encore_name": "ch-tests", "cloud_name": testName,
						"read_user_rid": "reader", "write_user_rid": "writer", "admin_user_rid": "admin",
					},
					// Without a read user of its own: reads are the writer's,
					// kept read-only by setting.
					{
						"rid": "db2", "encore_name": "ch-tests-fallback", "cloud_name": testName,
						"write_user_rid": "writer",
					},
				},
			}}},
			"credentials": testruntime.Object{"clickhouse_users": []testruntime.Object{
				user("reader"), user("writer"), user("admin"),
			}},
		},
	})
	code := m.Run()
	tearDown()
	os.Exit(code)
}

// serverSQL runs sql on the server as the test URL's user, outside the
// runtime, and returns its output.
func serverSQL(sql string) (string, error) {
	resp, err := http.Post(os.Getenv(testURLEnv), "text/plain", strings.NewReader(sql))
	if err != nil {
		return "", err
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(resp.Body)
	if resp.StatusCode != http.StatusOK {
		return "", fmt.Errorf("%s: %s", sql, body)
	}
	return string(body), nil
}

func setUp() error {
	stmts := []string{"CREATE DATABASE " + testName}
	grants := map[string]string{
		"reader": "SELECT, SHOW",
		"writer": "SELECT, SHOW, INSERT, ALTER UPDATE, ALTER DELETE",
		"admin":  "ALL",
	}
	for level, grant := range grants {
		u := testName + "_" + level
		stmts = append(stmts,
			fmt.Sprintf("CREATE USER %s IDENTIFIED WITH plaintext_password BY 'pw-%s'", u, level),
			fmt.Sprintf("GRANT %s ON %s.* TO %s", grant, testName, u))
	}
	for _, s := range stmts {
		if _, err := serverSQL(s); err != nil {
			return err
		}
	}
	return nil
}

func tearDown() {
	for _, level := range []string{"reader", "writer", "admin"} {
		_, _ = serverSQL("DROP USER IF EXISTS " + testName + "_" + level)
	}
	_, _ = serverSQL("DROP DATABASE IF EXISTS " + testName)
}

func testDB(t *testing.T) *Database {
	t.Helper()
	if os.Getenv(testURLEnv) == "" {
		t.Skipf("set %s to run against a ClickHouse server", testURLEnv)
	}
	return Named("ch-tests")
}

func mustExec(t *testing.T, db DatabaseRef, sql string, args ...any) {
	t.Helper()
	if _, err := db.Exec(context.Background(), sql, args...); err != nil {
		t.Fatal(err)
	}
}

type item struct {
	ID      uint64            `ch:"id"`
	Name    string            `json:"name"`
	At      time.Time         `ch:"at"`
	Day     string            `ch:"day"`
	UID     [16]byte          `ch:"uid"`
	IP      netip.Addr        `ch:"ip"`
	Tags    []string          `ch:"tags"`
	Attrs   map[string]uint32 `ch:"attrs"`
	Price   string            `ch:"price"`
	Note    *string           `ch:"note"`
	Big     *big.Int          `ch:"big"`
	Mood    string            `ch:"mood"`
	Ignored string            `ch:"-"`
}

func TestValuesRoundTrip(t *testing.T) {
	db := testDB(t)
	ctx := context.Background()
	mustExec(t, db.Admin(), `CREATE TABLE items (
		id UInt64, name String, at DateTime64(6, 'UTC'), day Date, uid UUID, ip IPv4,
		tags Array(String), attrs Map(String, UInt32), price Decimal(10, 2), note Nullable(String),
		big Int128, mood Enum8('happy' = 1, 'sad' = 2)
	) ENGINE = MergeTree ORDER BY id`)
	t.Cleanup(func() { mustExec(t, db.Admin(), "DROP TABLE items") })

	at := time.Date(2026, 11, 16, 12, 30, 0, 123456000, time.UTC)
	note := "hello"
	uid := [16]byte{0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8}
	big128, _ := new(big.Int).SetString("-85070591730234615865843651857942052864", 10)
	rows := []item{
		{ID: 1, Name: "widget", At: at, Day: "2026-11-16", UID: uid, IP: netip.MustParseAddr("10.0.0.1"),
			Tags: []string{"a", "b"}, Attrs: map[string]uint32{"x": 1}, Price: "12.50", Note: &note, Big: big128, Mood: "happy"},
		{ID: 2, Name: "gadget", At: at.Add(time.Hour), Day: "2026-11-17", IP: netip.MustParseAddr("10.0.0.2"),
			Big: big.NewInt(7), Mood: "sad"},
	}
	res, err := db.Insert(ctx, "items", rows, QueryID(testName+"_insert"))
	if err != nil {
		t.Fatal(err)
	}
	if res.RowsWritten != 2 || res.QueryID != testName+"_insert" {
		t.Errorf("insert result %+v", res)
	}

	var (
		id    uint64
		name  string
		gotAt time.Time
		day   time.Time
		gotID [16]byte
		uidS  string
		ip    netip.Addr
		tags  []string
		attrs map[string]uint32
		price string
		gotN  *string
		gotB  *big.Int
		mood  string
		anyV  any
	)
	r, err := db.Read().Query(ctx,
		"SELECT id, name, at, day, uid, uid, ip, tags, attrs, price, note, big, mood, tags FROM items WHERE id = {id:UInt64}",
		Param("id", 1))
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	if !r.Next() {
		t.Fatal(r.Err())
	}
	if err := r.Scan(&id, &name, &gotAt, &day, &gotID, &uidS, &ip, &tags, &attrs, &price, &gotN, &gotB, &mood, &anyV); err != nil {
		t.Fatal(err)
	}
	if id != 1 || name != "widget" || !gotAt.Equal(at) || gotAt.Location() != time.UTC ||
		!day.Equal(time.Date(2026, 11, 16, 0, 0, 0, 0, time.UTC)) || gotID != uid ||
		uidS != "6ba7b810-9dad-11d1-80b4-00c04fd430c8" || ip.String() != "10.0.0.1" ||
		len(tags) != 2 || attrs["x"] != 1 || price != "12.50" || gotN == nil || *gotN != "hello" ||
		gotB.Cmp(big128) != 0 || mood != "happy" || len(anyV.([]any)) != 2 {
		t.Errorf("scanned %v %q %v %v %x %q %v %v %v %q %v %v %q %v",
			id, name, gotAt, day, gotID, uidS, ip, tags, attrs, price, gotN, gotB, mood, anyV)
	}
	if got := strings.Join(r.ColumnTypes()[:4], ","); got != "UInt64,String,DateTime64(6, 'UTC'),Date" {
		t.Errorf("column types %s", got)
	}
	if r.Next() {
		t.Error("a second row")
	}
	if err := r.Err(); err != nil {
		t.Fatal(err)
	}

	// A NULL into a pointer; the default for a missing map key.
	var n2 *string
	if err := db.QueryRow(ctx, "SELECT note FROM items WHERE id = 2").Scan(&n2); err != nil || n2 != nil {
		t.Errorf("NULL note: %v %v", n2, err)
	}
	var count uint64
	if _, err := db.Insert(ctx, "items", []map[string]any{{"id": 3, "name": "m", "mood": "sad"}}); err != nil {
		t.Fatal(err)
	}
	if err := db.QueryRow(ctx, "SELECT count() FROM items WHERE day = '1970-01-01' AND id = 3").Scan(&count); err != nil || count != 1 {
		t.Errorf("defaults: %d %v", count, err)
	}
}

func TestParams(t *testing.T) {
	db := testDB(t)
	ctx := context.Background()
	at := time.Date(2026, 11, 16, 23, 30, 0, 500000000, time.FixedZone("x", -3600))
	var (
		date, dt, dt64 string
		arr            []time.Time
		tup            []any
		nul            *int
		m              map[string]int64
		u              string
		ip             string
		s              string
	)
	err := db.Read().QueryRow(ctx,
		`SELECT toString({d:Date}), toString({t:DateTime('UTC')}), toString({t64:DateTime64(3, 'UTC')}),
			{arr:Array(Date)}, {tup:Tuple(Date, String)}, {nul:Nullable(Int32)}, {m:Map(String, Int64)},
			toString({u:UUID}), toString({ip:IPv6}), {s:String}`,
		Param("d", at), Param("t", at), Param("t64", at), Param("arr", []time.Time{at}),
		Param("tup", []any{at, "x"}), Param("nul", nil), Param("m", map[string]int{"a": 1}),
		Param("u", "6ba7b810-9dad-11d1-80b4-00c04fd430c8"), Param("ip", netip.MustParseAddr("::1")),
		Param("s", "tab\there 'quoted' \\ back"),
	).Scan(&date, &dt, &dt64, &arr, &tup, &nul, &m, &u, &ip, &s)
	if err != nil {
		t.Fatal(err)
	}
	// 23:30 at -01:00 is the next day in UTC.
	if date != "2026-11-17" || dt != "2026-11-17 00:30:00" || dt64 != "2026-11-17 00:30:00.500" ||
		len(arr) != 1 || !arr[0].Equal(time.Date(2026, 11, 17, 0, 0, 0, 0, time.UTC)) ||
		len(tup) != 2 || tup[1] != "x" || nul != nil || m["a"] != 1 ||
		u != "6ba7b810-9dad-11d1-80b4-00c04fd430c8" || ip != "::1" || s != "tab\there 'quoted' \\ back" {
		t.Errorf("got %q %q %q %v %v %v %v %q %q %q", date, dt, dt64, arr, tup, nul, m, u, ip, s)
	}
}

func TestErrors(t *testing.T) {
	db := testDB(t)
	ctx := context.Background()

	_, err := db.Query(ctx, "SELECT * FROM nope")
	var chErr *Error
	if !errors.As(err, &chErr) || chErr.Kind != Server || chErr.Code != 60 || chErr.Name != "UNKNOWN_TABLE" {
		t.Errorf("unknown table: %#v", err)
	}
	if !errors.Is(err, &Error{Kind: Server, Name: "UNKNOWN_TABLE"}) {
		t.Errorf("errors.Is: %v", err)
	}

	var n uint64
	if err := db.QueryRow(ctx, "SELECT number FROM numbers(0)").Scan(&n); !errors.Is(err, ErrNoRows) {
		t.Errorf("no rows: %v", err)
	}
	if err := db.QueryRow(ctx, "SELECT number FROM numbers(2)").Scan(&n); !errors.Is(err, ErrTooManyRows) {
		t.Errorf("too many rows: %v", err)
	}
	if _, err := db.Query(ctx, "SELECT 1", 5); !errors.Is(err, ErrInvalidArgument) {
		t.Errorf("positional argument: %v", err)
	}

	// A read handle can't write, with its own user or the writer's.
	mustExec(t, db.Admin(), "CREATE TABLE writes (n UInt8) ENGINE = Memory")
	t.Cleanup(func() { mustExec(t, db.Admin(), "DROP TABLE writes") })
	for _, ref := range []DatabaseRef{db.Read(), Named("ch-tests-fallback").Read()} {
		_, err := ref.Exec(ctx, "INSERT INTO writes VALUES (1)")
		if !errors.As(err, &chErr) || chErr.Kind != Server {
			t.Errorf("a read handle's insert: %v", err)
		}
		if _, err := ref.Insert(ctx, "writes", []map[string]any{{"n": 1}}); !errors.Is(err, ErrServer) {
			t.Errorf("a read handle's Insert: %v", err)
		}
	}
	if _, err := Named("ch-tests-fallback").Admin().Exec(ctx, "SELECT 1"); !errors.Is(err, ErrUnavailable) {
		t.Errorf("admin without an admin user: %v", err)
	}
	if _, err := db.Write().Exec(ctx, "DROP TABLE writes"); !errors.Is(err, ErrServer) {
		t.Errorf("a write handle's DROP: %v", err)
	}

	// An exception after rows have streamed.
	// Streamed from the start, so the exception comes after rows.
	rows, err := db.Query(ctx, "SELECT number, throwIf(number = 300000, 'boom') FROM numbers(600000)",
		Settings{"max_block_size": 1000, "http_response_buffer_size": 1})
	if err != nil {
		t.Fatal(err)
	}
	read := 0
	for rows.Next() {
		read++
	}
	if err := rows.Err(); !errors.As(err, &chErr) || chErr.Code != 395 || read == 0 {
		t.Errorf("mid-stream exception after %d rows: %v", read, err)
	}

	// Settings reach the server; an unknown one is its error.
	if _, err := db.Exec(ctx, "SELECT 1", Settings{"no_such_setting": 1}); !errors.Is(err, ErrServer) {
		t.Errorf("unknown setting: %v", err)
	}
	var threads string
	if err := db.QueryRow(ctx, "SELECT getSetting('max_threads')", Settings{"max_threads": 3}).Scan(&threads); err != nil || threads != "3" {
		t.Errorf("setting: %q %v", threads, err)
	}
}

func TestStreamsAndCancels(t *testing.T) {
	db := testDB(t)
	ctx := context.Background()

	var sum, count uint64
	rows, err := db.Read().Query(ctx, "SELECT number FROM numbers(100000)", QueryID(testName+"_stream"))
	if err != nil {
		t.Fatal(err)
	}
	if rows.QueryID() != testName+"_stream" {
		t.Errorf("query id %q", rows.QueryID())
	}
	for rows.Next() {
		var n uint64
		if err := rows.Scan(&n); err != nil {
			t.Fatal(err)
		}
		sum += n
		count++
	}
	if err := rows.Err(); err != nil || count != 100000 || sum != 99999*100000/2 {
		t.Errorf("read %d rows summing %d: %v", count, sum, err)
	}

	// A query whose context ends stops on the server.
	id := testName + "_cancel"
	cctx, cancel := context.WithTimeout(ctx, 300*time.Millisecond)
	defer cancel()
	start := time.Now()
	_, err = db.Read().Exec(cctx, "SELECT count() FROM numbers(100000000000) WHERE sipHash64(number) = 0", QueryID(id))
	if !errors.Is(err, context.DeadlineExceeded) || time.Since(start) > 5*time.Second {
		t.Errorf("canceled exec: %v after %s", err, time.Since(start))
	}
	waitGone(t, id)

	// So does one whose rows are closed early.
	id = testName + "_close"
	rows, err = db.Read().Query(ctx, "SELECT number FROM numbers(100000000000) WHERE sipHash64(number) % 1000 = 0",
		// Streamed from the start: the server otherwise holds the first
		// 10 MiB of a response back.
		QueryID(id), Settings{"max_block_size": 100, "http_response_buffer_size": 1})
	if err != nil {
		t.Fatal(err)
	}
	if !rows.Next() {
		t.Fatal(rows.Err())
	}
	rows.Close()
	waitGone(t, id)
}

// waitGone waits for the query id to stop running on the server.
func waitGone(t *testing.T, id string) {
	t.Helper()
	deadline := time.Now().Add(10 * time.Second)
	for {
		out, err := serverSQL(fmt.Sprintf("SELECT count() FROM system.processes WHERE query_id = '%s'", id))
		if err != nil {
			t.Fatal(err)
		}
		if strings.TrimSpace(out) == "0" {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("the query %s still runs on the server", id)
		}
		time.Sleep(100 * time.Millisecond)
	}
}

func TestConnectionString(t *testing.T) {
	db := testDB(t)
	for _, c := range []struct {
		ref  func() (string, error)
		user string
	}{
		{db.ConnectionString, testName + "_writer"},
		{db.Read().ConnectionString, testName + "_reader"},
		{db.Admin().ConnectionString, testName + "_admin"},
		{Named("ch-tests-fallback").Read().ConnectionString, testName + "_writer"},
	} {
		s, err := c.ref()
		if err != nil {
			t.Fatal(err)
		}
		u, err := url.Parse(s)
		if err != nil {
			t.Fatal(err)
		}
		if u.User.Username() != c.user || u.Path != "/"+testName {
			t.Errorf("connection string %s", s)
		}
		// It connects.
		pw, _ := u.User.Password()
		q := url.Values{"database": {testName}, "user": {u.User.Username()}, "password": {pw}}
		resp, err := http.Post(u.Scheme+"://"+u.Host+"/?"+q.Encode(), "text/plain", strings.NewReader("SELECT currentDatabase()"))
		if err != nil {
			t.Fatal(err)
		}
		body, _ := io.ReadAll(resp.Body)
		resp.Body.Close()
		if strings.TrimSpace(string(body)) != testName {
			t.Errorf("connected to %q", body)
		}
	}
	if _, err := Named("ch-tests-fallback").Admin().ConnectionString(); !errors.Is(err, ErrUnavailable) {
		t.Errorf("admin without a user: %v", err)
	}
	if _, err := Named("not-configured").ConnectionString(); !errors.Is(err, ErrUnavailable) {
		t.Errorf("a database not configured: %v", err)
	}
}

// Queries waiting for the server hold no thread, only their goroutine: as
// many as the server will take can wait at once.
func TestWaitingQueriesHoldNoThread(t *testing.T) {
	db := testDB(t)
	ctx := context.Background()
	if _, err := db.Read().Exec(ctx, "SELECT 1"); err != nil {
		t.Fatal(err)
	}
	threads := pprof.Lookup("threadcreate")
	before := threads.Count()

	const queries = 100
	errs := make(chan error, queries)
	for range queries {
		go func() {
			_, err := db.Read().Exec(ctx, "SELECT sleep(1)")
			errs <- err
		}()
	}
	for range queries {
		if err := <-errs; err != nil {
			t.Fatal(err)
		}
	}
	if made := threads.Count() - before; made > queries/4 {
		t.Errorf("%d queries waiting made %d threads", queries, made)
	}
}
