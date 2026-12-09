package redis

import (
	"context"
	"crypto/sha1"
	"errors"
	"fmt"
	"os"
	"slices"
	"testing"
	"time"

	"sdk.encore.dev/v2/internal/testruntime"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

// server is the fake Redis the database connects to; see fakeServer.
var server = startFakeServer()

// TestMain gives the runtime one Redis database, "test-db", whose keys are
// under the prefix "p/", on the fake server.
func TestMain(m *testing.M) {
	testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": "local",
		},
		"infra": obj{
			"resources": obj{"redis_clusters": []obj{{
				"rid":     "redis",
				"servers": []obj{{"rid": "redis-server", "host": server.addr(), "kind": "primary"}},
				"databases": []obj{{
					"rid": "redis-db", "encore_name": "test-db", "key_prefix": "p/",
					"conn_pools": []obj{{"role_rid": "redis-role", "max_connections": 4}},
				}},
			}}},
			"credentials": obj{"redis_roles": []obj{{"rid": "redis-role"}}},
		},
		"deployment": obj{"deploy_id": "test-deploy", "hosted_services": []obj{{"name": "svc"}}},
	})
	os.Exit(m.Run())
}

var DB = NewDatabase("test-db", DatabaseConfig{})

func must[T any](t *testing.T) func(T, error) T {
	return func(v T, err error) T {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
		return v
	}
}

// expect checks the commands the server received since the last reset,
// each joined by spaces.
func expect(t *testing.T, want ...string) {
	t.Helper()
	if got := server.commands(); !slices.Equal(got, want) {
		t.Errorf("sent %q,\nwant %q", got, want)
	}
}

// Commands cross the FFI with the database's key prefix, binary arguments
// intact, and each kind of reply comes back decoded.
func TestCommandsAndRepliesCrossTheFFI(t *testing.T) {
	server.reset()
	ctx := context.Background()
	server.script("GET", bulk("ada"), nilReply, bulk("\x00\xff\r\n"))
	server.script("INCRBY", integer(2))
	server.script("INCRBYFLOAT", bulk("2.5"))
	server.script("MGET", array(bulk("ada"), nilReply))

	if err := DB.String.Set(ctx, "name", "ada"); err != nil {
		t.Fatal(err)
	}
	if got := must[string](t)(DB.String.Get(ctx, "name").Text()); got != "ada" {
		t.Errorf("Get = %q, want ada", got)
	}
	if _, err := DB.String.Get(ctx, "missing").Text(); !errors.Is(err, ErrNil) {
		t.Errorf("Get of a nil reply = %v, want ErrNil", err)
	}
	if got := must[[]byte](t)(DB.String.Get(ctx, "bin").Bytes()); string(got) != "\x00\xff\r\n" {
		t.Errorf("Get of binary = %q", got)
	}
	if got := must[int64](t)(DB.String.Incr(ctx, "visits", 2)); got != 2 {
		t.Errorf("Incr = %d, want 2", got)
	}
	if got := must[float64](t)(DB.String.IncrFloat(ctx, "visits", 0.5)); got != 2.5 {
		t.Errorf("IncrFloat = %v, want 2.5", got)
	}
	vals := must[[]*string](t)(DB.String.Mget(ctx, "name", "missing").OptionalTexts())
	if len(vals) != 2 || vals[0] == nil || *vals[0] != "ada" || vals[1] != nil {
		t.Errorf("Mget = %v, want [ada <nil>]", vals)
	}
	if err := DB.String.Set(ctx, "bin", []byte("\x00\xff\r\n")); err != nil {
		t.Fatal(err)
	}
	expect(t,
		"SET p/name ada",
		"GET p/name",
		"GET p/missing",
		"GET p/bin",
		"INCRBY p/visits 2",
		"INCRBYFLOAT p/visits 0.5",
		"MGET p/name p/missing",
		"SET p/bin \x00\xff\r\n",
	)
}

func TestServerErrorsCrossTheFFI(t *testing.T) {
	server.reset()
	server.script("GET", "-WRONGTYPE Operation against a key holding the wrong kind of value\r\n")
	_, err := DB.String.Get(context.Background(), "list").Text()
	var serverErr *ServerError
	if !errors.As(err, &serverErr) || serverErr.Code() != "WRONGTYPE" {
		t.Fatalf("Get = %v, want a WRONGTYPE ServerError", err)
	}
}

func TestArgumentsThatCannotBeSentFailTheCommand(t *testing.T) {
	server.reset()
	if err := DB.String.Set(context.Background(), "bad", struct{}{}); err == nil {
		t.Fatal("Set with a struct succeeded")
	}
	expect(t) // Nothing was sent.
}

// A database the runtime config doesn't name fails at the FFI, without a
// connection.
func TestAnUnconfiguredDatabaseFails(t *testing.T) {
	server.reset()
	absent := NewDatabase("absent", DatabaseConfig{})
	if err := absent.String.Set(context.Background(), "k", "v"); err == nil {
		t.Fatal("Set on an unconfigured database succeeded")
	}
	expect(t)
}

// A pipeline's commands go in one batch, and each reply comes back with its
// own error.
func TestPipelineRepliesCrossTheFFIOneEach(t *testing.T) {
	server.reset()
	server.script("LPUSH", "-WRONGTYPE Operation against a key holding the wrong kind of value\r\n")
	server.script("GET", bulk("v"))
	pipe := DB.Pipeline()
	pipe.String.Set("s", "v")
	pipe.List.Lpush("s", "x")
	pipe.String.Get("s")
	replies, err := pipe.Exec(context.Background())

	var serverErr *ServerError
	if !errors.As(err, &serverErr) || serverErr.Code() != "WRONGTYPE" {
		t.Fatalf("Exec error = %v, want the WRONGTYPE of the second command", err)
	}
	if len(replies) != 3 {
		t.Fatalf("got %d replies, want 3", len(replies))
	}
	if err := replies[0].Err(); err != nil {
		t.Errorf("first reply: %v", err)
	}
	if replies[1].Err() == nil {
		t.Error("second reply succeeded")
	}
	if got := must[string](t)(replies[2].Text()); got != "v" {
		t.Errorf("third reply = %q, want v", got)
	}
	if pipe.Len() != 0 {
		t.Errorf("the pipeline holds %d commands after Exec", pipe.Len())
	}
	expect(t, "SET p/s v", "LPUSH p/s x", "GET p/s")
}

// A transaction is sent in MULTI and EXEC, and its replies are EXEC's.
func TestTransactionsAreSentInMultiExec(t *testing.T) {
	server.reset()
	server.script("EXEC", array(integer(1), integer(2), integer(1)))
	tx := DB.Transaction()
	tx.String.Incr("hits", 1).Incr("hits", 1)
	tx.Hash.Hset("user", "seen", 42)
	replies := must[[]Reply](t)(tx.Exec(context.Background()))
	if got := must[int64](t)(replies[1].Int64()); got != 2 {
		t.Errorf("second Incr = %d, want 2", got)
	}
	expect(t, "MULTI", "INCRBY p/hits 1", "INCRBY p/hits 1", "HSET p/user seen 42", "EXEC")
}

// An EXEC aborted because a watched key changed runs the body again, on the
// connection that watches.
func TestWatchRunsAgainWhenExecIsAborted(t *testing.T) {
	server.reset()
	server.script("GET", bulk("100"))
	server.script("EXEC", nilReply, array(okReply))
	attempts := 0
	err := DB.Watch(context.Background(), []string{"balance"}, func(ctx context.Context, conn *Conn, tx *WatchedTransaction) error {
		attempts++
		balance, err := conn.String.Get(ctx, "balance").Int64()
		if err != nil {
			return err
		}
		tx.String.Set("balance", balance-10)
		return nil
	})
	if err != nil {
		t.Fatal(err)
	}
	if attempts != 2 {
		t.Errorf("body ran %d times, want 2", attempts)
	}
	round := []string{"WATCH p/balance", "GET p/balance", "MULTI", "SET p/balance 90", "EXEC"}
	expect(t, append(round, round...)...)
}

// A watched transaction that sends nothing, having no commands or one that
// cannot be sent, unwatches the keys itself: no EXEC forgets them, and the
// next transaction on the connection must not depend on them.
func TestWatchedTransactionsThatSendNothingUnwatch(t *testing.T) {
	ctx := context.Background()
	for _, tc := range []struct {
		name    string
		queue   func(tx *WatchedTransaction)
		wantErr bool
	}{
		{"no commands", func(tx *WatchedTransaction) {}, false},
		{"a command that cannot be sent", func(tx *WatchedTransaction) { tx.String.Set("k", struct{}{}) }, true},
	} {
		server.reset()
		server.script("EXEC", array(okReply))
		conn := must[*Conn](t)(DB.Acquire(ctx))
		if err := conn.Watch(ctx, "k"); err != nil {
			t.Fatal(err)
		}
		tx := conn.Transaction()
		tc.queue(tx)
		if _, err := tx.Exec(ctx); (err != nil) != tc.wantErr {
			t.Errorf("%s: Exec = %v", tc.name, err)
		}
		tx = conn.Transaction()
		tx.String.Set("k", "v")
		if _, err := tx.Exec(ctx); err != nil {
			t.Errorf("%s: the next transaction: %v", tc.name, err)
		}
		conn.Close()
		expect(t, "WATCH p/k", "UNWATCH", "MULTI", "SET p/k v", "EXEC")
	}
}

// Scanning follows the cursor until it is 0, matches under the prefix, and
// yields the keys without it.
func TestScanFollowsTheCursorAndStripsThePrefix(t *testing.T) {
	server.reset()
	server.script("SCAN", array(bulk("7"), array(bulk("p/a1"))), array(bulk("0"), array(bulk("p/a2"))))
	var keys []string
	for key, err := range DB.Read().Generic.Scan(context.Background(), ScanOptions{Pattern: "a*"}) {
		if err != nil {
			t.Fatal(err)
		}
		keys = append(keys, key)
	}
	if want := []string{"a1", "a2"}; !slices.Equal(keys, want) {
		t.Errorf("Scan = %v, want %v", keys, want)
	}
	expect(t, "SCAN 0 MATCH p/a*", "SCAN 7 MATCH p/a*")
}

// A script runs by its hash, and its source is sent once the server says it
// lacks it.
func TestScriptsSendTheirSourceWhenTheServerLacksIt(t *testing.T) {
	server.reset()
	ctx := context.Background()
	source := `return redis.call("del", KEYS[1])`
	script := NewScript(source)
	sha := fmt.Sprintf("%x", sha1.Sum([]byte(source)))

	// A read handle refuses a script that may write, before sending it.
	if err := DB.Read().Script(script).Key("lock").Invoke(ctx).Err(); err == nil {
		t.Error("a read handle ran a script that may write")
	}
	expect(t)

	server.script("EVALSHA", "-NOSCRIPT No matching script. Please use EVAL.\r\n", integer(0))
	server.script("EVAL", integer(1))
	if got := must[int64](t)(DB.Script(script).Key("lock").Arg("token").Invoke(ctx).Int64()); got != 1 {
		t.Errorf("first Invoke = %d, want 1", got)
	}
	if got := must[int64](t)(DB.Script(script).Key("lock").Arg("token").Invoke(ctx).Int64()); got != 0 {
		t.Errorf("second Invoke = %d, want 0", got)
	}
	expect(t,
		"EVALSHA "+sha+" 1 p/lock token",
		"EVAL "+source+" 1 p/lock token",
		"EVALSHA "+sha+" 1 p/lock token",
	)
}

// A subscription runs on a connection of its own; its messages come back
// across the FFI until it is closed.
func TestSubscriptionsCrossTheFFI(t *testing.T) {
	server.reset()
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	sub := must[*Subscription](t)(DB.Pubsub.Subscribe(ctx, "news"))
	expect(t, "SUBSCRIBE p/news")

	server.publish(t, "p/news", "hello")
	msg := must[Message](t)(sub.Next(ctx))
	if msg.Channel != "news" || string(msg.Payload) != "hello" {
		t.Errorf("Next = %+v, want hello on news", msg)
	}
	sub.Close()
	if _, err := sub.Next(ctx); !errors.Is(err, ErrClosed) {
		t.Errorf("Next after Close = %v, want ErrClosed", err)
	}
}

func TestReplyDecoding(t *testing.T) {
	// array [nil, 7, bulk "x", status "OK", error "ERR no", double 1.5, bool true]
	enc := []byte{4, 7, 0, 0, 0, 0, 1}
	enc = append(enc, 7, 0, 0, 0, 0, 0, 0, 0)
	enc = append(enc, 2, 1, 0, 0, 0, 'x')
	enc = append(enc, 3, 2, 0, 0, 0, 'O', 'K')
	enc = append(enc, 9, 6, 0, 0, 0, 'E', 'R', 'R', ' ', 'n', 'o')
	enc = append(enc, 7, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f)
	enc = append(enc, 8, 1)
	v, err := decodeReply(enc)
	if err != nil {
		t.Fatal(err)
	}
	replies := must[[]Reply](t)(Reply{v: v}.Replies())
	if !replies[0].IsNil() {
		t.Error("element 0 is not nil")
	}
	if got := must[int64](t)(replies[1].Int64()); got != 7 {
		t.Errorf("element 1 = %d", got)
	}
	if got := must[string](t)(replies[2].Text()); got != "x" {
		t.Errorf("element 2 = %q", got)
	}
	if got := must[bool](t)(replies[3].Bool()); !got {
		t.Error("OK is not true")
	}
	var serverErr *ServerError
	if !errors.As(replies[4].Err(), &serverErr) || serverErr.Code() != "ERR" {
		t.Errorf("element 4 = %v", replies[4].Err())
	}
	if got := must[float64](t)(replies[5].Float64()); got != 1.5 {
		t.Errorf("element 5 = %v", got)
	}
	if got := must[bool](t)(replies[6].Bool()); !got {
		t.Error("element 6 is not true")
	}
	if _, err := decodeReply(append(enc, 0)); err == nil {
		t.Error("trailing bytes decoded")
	}
	if _, err := decodeReply(enc[:len(enc)-1]); err == nil {
		t.Error("a truncated reply decoded")
	}
}

// The core removes the database's prefix from the keys a stream read's reply
// names.
func TestStreamReadKeysLoseThePrefix(t *testing.T) {
	server.reset()
	server.script("XREAD", array(array(bulk("p/orders"), array())))
	streams := must[[]Stream](t)(DB.Stream.Xread(context.Background(), []string{"orders"}, []string{"0"}).Streams())
	if len(streams) != 1 || streams[0].Key != "orders" {
		t.Errorf("streams = %+v, want one named orders", streams)
	}
}

func TestBlockingPopsNameTheirKeyAndTimeOutAsNil(t *testing.T) {
	server.reset()
	ctx := context.Background()
	server.script("BLPOP", array(bulk("p/jobs"), bulk("job")), nilReply)
	server.script("BLMPOP", array(bulk("p/jobs"), array(bulk("a"), bulk("b"))))
	server.script("BZPOPMIN", array(bulk("p/top"), bulk("a"), bulk("1.5")))
	server.script("BZMPOP", array(bulk("p/top"), array(array(bulk("c"), bulk("3")))))

	popped := must[*Popped](t)(DB.List.Blpop(ctx, 5*time.Second, "none", "jobs"))
	if popped == nil || popped.Key != "jobs" || must[string](t)(popped.Value.Text()) != "job" {
		t.Errorf("Blpop = %+v", popped)
	}
	if popped := must[*Popped](t)(DB.List.Blpop(ctx, 250*time.Millisecond, "jobs")); popped != nil {
		t.Errorf("Blpop that timed out = %+v, want nil", popped)
	}
	many := must[*PoppedMany](t)(DB.List.Blmpop(ctx, 0, Left, 2, "jobs"))
	if many == nil || many.Key != "jobs" || len(many.Values) != 2 {
		t.Errorf("Blmpop = %+v", many)
	}
	scored := must[*PoppedScored](t)(DB.SortedSet.Bzpopmin(ctx, time.Second, "top"))
	if scored == nil || scored.Key != "top" || scored.Score != 1.5 {
		t.Errorf("Bzpopmin = %+v", scored)
	}
	members := must[*PoppedScoredMany](t)(DB.SortedSet.Bzmpop(ctx, time.Second, Max, 2, "top"))
	if members == nil || len(members.Members) != 1 || members.Members[0] != (ScoredMember{"c", 3}) {
		t.Errorf("Bzmpop = %+v", members)
	}
	DB.Stream.XreadBlock(ctx, 100*time.Millisecond, 10, []string{"s"}, []string{"$"})
	expect(t,
		"BLPOP p/none p/jobs 5",
		"BLPOP p/jobs 0.25",
		"BLMPOP 0 1 p/jobs LEFT COUNT 2",
		"BZPOPMIN p/top 1",
		"BZMPOP 1 1 p/top MAX COUNT 2",
		"XREAD COUNT 10 BLOCK 100 STREAMS p/s $",
	)
}

// A blocking command waits on a connection of its own, which the context
// ends.
func TestABlockingPopEndsWithItsContext(t *testing.T) {
	server.reset()
	server.script("BLPOP", "") // No reply: it waits.
	ctx, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
	defer cancel()
	start := time.Now()
	_, err := DB.List.Blpop(ctx, 0, "jobs")
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("Blpop = %v, want the context's deadline", err)
	}
	if waited := time.Since(start); waited > 2*time.Second {
		t.Errorf("Blpop waited %v after its context was done", waited)
	}
	// The pool's connections are not held up by it.
	server.script("GET", bulk("v"))
	if got := must[string](t)(DB.String.Get(context.Background(), "k").Text()); got != "v" {
		t.Errorf("Get = %q", got)
	}
}

func TestHyperLogLogs(t *testing.T) {
	server.reset()
	ctx := context.Background()
	server.script("PFADD", integer(1))
	server.script("PFCOUNT", integer(3))
	if !must[bool](t)(DB.HyperLogLog.Pfadd(ctx, "day", "a", "b")) {
		t.Error("Pfadd = false")
	}
	if got := must[int64](t)(DB.Read().HyperLogLog.Pfcount(ctx, "day", "week")); got != 3 {
		t.Errorf("Pfcount = %d", got)
	}
	if err := DB.HyperLogLog.Pfmerge(ctx, "week", "mon", "tue"); err != nil {
		t.Fatal(err)
	}
	expect(t, "PFADD p/day a b", "PFCOUNT p/day p/week", "PFMERGE p/week p/mon p/tue")
}

func TestBitfields(t *testing.T) {
	server.reset()
	ctx := context.Background()
	server.script("BITFIELD", array(integer(0), integer(200), nilReply))
	server.script("BITFIELD_RO", array(integer(-56)))
	got := must[[]*int64](t)(DB.Bitmap.Bitfield("b").
		Set("u8", 0, 200).
		Get("u8", "#0").
		Overflow(OverflowFail).
		IncrBy("u8", 0, 100).
		Invoke(ctx))
	if len(got) != 3 || *got[0] != 0 || *got[1] != 200 || got[2] != nil {
		t.Errorf("Bitfield = %v", got)
	}
	ro := must[[]*int64](t)(DB.Read().Bitmap.BitfieldRo("b").Get("i8", 0).Invoke(ctx))
	if len(ro) != 1 || *ro[0] != -56 {
		t.Errorf("BitfieldRo = %v", ro)
	}
	if _, err := DB.Bitmap.Bitfield("b").Get("u8", 1.5).Invoke(ctx); err == nil {
		t.Error("a float offset was sent")
	}
	tx := DB.Transaction()
	tx.Bitmap.Bitfield("b").IncrBy("i5", 3, 1).Queue()
	tx.Exec(ctx)
	expect(t,
		"BITFIELD p/b SET u8 0 200 GET u8 #0 OVERFLOW FAIL INCRBY u8 0 100",
		"BITFIELD_RO p/b GET i8 0",
		"MULTI", "BITFIELD p/b INCRBY i5 3 1", "EXEC",
	)
}

func TestACommandTheGroupsLackIsSentByName(t *testing.T) {
	server.reset()
	ctx := context.Background()
	server.script("OBJECT", integer(3))
	if got := must[int64](t)(DB.Command("OBJECT").Arg("FREQ").Key("hot").Invoke(ctx).Int64()); got != 3 {
		t.Errorf("OBJECT FREQ = %d", got)
	}
	DB.Read().Command("TYPE").Key("k").Invoke(ctx)
	pipe := DB.Pipeline()
	pipe.Command("INCRBY").Key("n").Arg(2).Queue()
	pipe.Exec(ctx)

	// Refused before anything is sent.
	for _, refused := range []*CommandInvocation{
		DB.Command("FLUSHALL"),
		DB.Command("PFMERGE").Key("d").Key("a").Arg("b"),
		DB.Read().Command("SET").Key("k").Arg("v"),
	} {
		if err := refused.Invoke(ctx).Err(); !errors.Is(err, ErrRefused) {
			t.Errorf("refused command = %v, want ErrRefused", err)
		}
	}
	conn := must[*Conn](t)(DB.Acquire(ctx))
	if err := conn.Command("BLPOP").Key("q").Arg(1).Invoke(ctx).Err(); !errors.Is(err, ErrRefused) {
		t.Errorf("BLPOP on a connection = %v, want ErrRefused", err)
	}
	conn.Close()
	expect(t, "OBJECT FREQ p/hot", "TYPE p/k", "INCRBY p/n 2")
}

func TestEscapeGlob(t *testing.T) {
	if got := escapeGlob(`t*1?[x]\`); got != `t\*1\?\[x\]\\` {
		t.Errorf("escapeGlob = %q", got)
	}
}
