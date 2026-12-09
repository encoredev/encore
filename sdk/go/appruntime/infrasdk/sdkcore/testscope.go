package sdkcore

/*
#include <stdlib.h>
#include "encore_sdk_core.h"
*/
import "C"

import (
	"encoding/json/v2"
	"fmt"
	"sync"
	"time"

	"go.opentelemetry.io/otel/trace"
)

// Each test's infrastructure, as the core's test scope holds it. A scope is
// named by an id; the calls here act for the test of that id. See the
// core's ffi/test_scope.rs.

// MaxDeliveries is the most messages one Deliver hands a subscription: more
// is a handler that publishes to its own topic for ever.
const MaxDeliveries = C.ENCORE_TEST_MAX_DELIVERIES

// TestScopesEnabled reports whether each test can have infrastructure of its
// own: the core is in test mode.
func TestScopesEnabled() bool {
	return C.encore_test_scopes_enabled(Get().h) == 1
}

// testDotenv is what the app's .env files set for a test process, in order.
func testDotenv(rt *Runtime) ([][2]string, error) {
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_dotenv(rt.h, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	var pairs [][2]string
	if err := json.Unmarshal(bufBytes(out), &pairs); err != nil {
		return nil, err
	}
	return pairs, nil
}

// TestBegin begins a test, named name for diagnostics, and returns its id.
func TestBegin(name string) (string, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()
	var id *C.char
	var cErr *C.char
	if C.encore_test_begin(rt.h, cName, &id, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(id), nil
}

// TestEnd ends the test id, releasing its instances. Free the handles opened
// for it first.
func TestEnd(id string) {
	rt := Get()
	cID, free := cString(id)
	defer free()
	C.encore_test_end(rt.h, cID)
}

// TestUseFixture makes the test id's resources start from the fixture
// fixture, or from their initial state for "".
func TestUseFixture(id, fixture string) error {
	rt := Get()
	cID, free := cString(id)
	defer free()
	cFixture, freeFixture := optCString(fixture)
	defer freeFixture()
	var cErr *C.char
	if C.encore_test_use_fixture(rt.h, cID, cFixture, &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// TestFixtureAcquire asks for the fixture name, which starts from the
// fixture parent, or nothing for "". It blocks while another process builds
// it. buildID is empty when the fixture is built; otherwise it is the id of a
// test to run the fixture's setup in, then TestFixtureSave, or
// TestFixtureFail and TestEnd if the setup fails.
func TestFixtureAcquire(name, parent string) (buildID string, err error) {
	rt := Get()
	cName, free := cString(name)
	defer free()
	cParent, freeParent := optCString(parent)
	defer freeParent()
	var id *C.char
	var cErr *C.char
	if C.encore_test_fixture_acquire(rt.h, cName, cParent, &id, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(id), nil
}

// TestFixtureSave saves the resources of the test id as the fixture name.
// The test is ended, its resources kept: free the handles opened for it
// first.
func TestFixtureSave(name, id string) error {
	rt := Get()
	cName, free := cString(name)
	defer free()
	cID, freeID := cString(id)
	defer freeID()
	var cErr *C.char
	if C.encore_test_fixture_save(rt.h, cName, cID, &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// TestFixtureFail gives up building the fixture name, saying why.
func TestFixtureFail(name, message string) {
	rt := Get()
	cName, free := cString(name)
	defer free()
	cMsg, freeMsg := cString(message)
	defer freeMsg()
	C.encore_test_fixture_fail(rt.h, cName, cMsg)
}

// TestPostgres opens the test id's pool for the database name, on an instance
// provisioned for the test. Close it with (*PostgresDB).Close before the test
// ends.
func TestPostgres(id, name string) (*PostgresDB, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	h := C.encore_test_postgres(rt.h, cID, cName, &cErr)
	if h == nil {
		return nil, goErr(cErr)
	}
	return &PostgresDB{h: h}, nil
}

// Close closes a pool TestPostgres opened. The app's pools are never closed.
func (db *PostgresDB) Close() { C.encore_postgres_close(db.h) }

// TestPostgresConnString is the connection string of the test id's instance
// of the database name, for access.
func TestPostgresConnString(id, name string, access PostgresAccess) (string, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var out *C.char
	var cErr *C.char
	if C.encore_test_postgres_conn_string(rt.h, cID, cName, C.int(access), &out, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(out), nil
}

// TestClickHouse opens a handle to the test id's instance of the ClickHouse
// database name, provisioned (and migrated) for the test. Close it with
// (*ClickHouseDB).Close before the test ends.
func TestClickHouse(id, name string) (*ClickHouseDB, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	h := C.encore_test_clickhouse(rt.h, cID, cName, &cErr)
	if h == nil {
		return nil, goErr(cErr)
	}
	return &ClickHouseDB{h: h}, nil
}

// TestRedis opens a client for the test id's instance of the Redis database
// name. Free it before the test ends.
func TestRedis(id, name string) (*RedisClient, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	c := C.encore_test_redis(rt.h, cID, cName, &cErr)
	if c == nil {
		return nil, goErr(cErr)
	}
	return &RedisClient{c: c}, nil
}

// TestBucket opens the test id's instance of the bucket name. Free it before
// the test ends.
func TestBucket(id, name string) (*Bucket, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	b := C.encore_test_bucket(rt.h, cID, cName, &cErr)
	if b == nil {
		return nil, goErr(cErr)
	}
	return &Bucket{b: b}, nil
}

// TestPublish records a message the test id published to topic, as
// PubsubPublish takes it, and returns its id. It is not sent.
func TestPublish(id, topic string, payload []byte, attrs map[string]string, orderingKey string) (string, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cTopic, free := cString(topic)
	defer free()
	cKey, freeKey := orderingKeyString(orderingKey)
	defer freeKey()
	cAttrs, freeAttrs, err := attrsJSON(attrs)
	if err != nil {
		return "", err
	}
	defer freeAttrs()

	var outID *C.char
	var cErr *C.char
	if C.encore_test_publish(rt.h, cID, cTopic, bytesPtr(payload), C.size_t(len(payload)), cAttrs, cKey, &outID, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(outID), nil
}

// TestMessage is a message a test published.
type TestMessage struct {
	ID                   string            `json:"id"`
	Data                 []byte            `json:"data"`
	Attributes           map[string]string `json:"attributes"`
	OrderingKey          string            `json:"ordering_key"`
	PublishTimeUnixNanos int64             `json:"publish_time_unix_nanos"`
	// Attempt is which delivery of the message this is, from 1, for one
	// TestNextDelivery returns.
	Attempt int `json:"attempt"`
}

// TestPublished is what the test id published to topic, in order.
func TestPublished(id, topic string) ([]TestMessage, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cTopic, free := cString(topic)
	defer free()
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_published(rt.h, cID, cTopic, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	var msgs []TestMessage
	if err := json.Unmarshal(bufBytes(out), &msgs); err != nil {
		return nil, fmt.Errorf("encore: the runtime's published messages: %w", err)
	}
	return msgs, nil
}

// TestNextDelivery is the next message the test id published to topic that
// subscription has not handled, or nil once it has handled them all. Settle
// it with TestSettleDelivery.
func TestNextDelivery(id, topic, subscription string) (*TestMessage, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cTopic, freeTopic := cString(topic)
	defer freeTopic()
	cSub, freeSub := cString(subscription)
	defer freeSub()
	var found C.int
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_next_delivery(rt.h, cID, cTopic, cSub, &found, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	if found != 1 {
		return nil, nil
	}
	var msg TestMessage
	if err := json.Unmarshal(bufBytes(out), &msg); err != nil {
		return nil, fmt.Errorf("encore: the runtime's next delivery: %w", err)
	}
	return &msg, nil
}

// TestSettleDelivery settles the message TestNextDelivery last returned for
// subscription: past it once handled, or handed over again, as its next
// attempt, if not.
func TestSettleDelivery(id, topic, subscription string, handled bool) error {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cTopic, freeTopic := cString(topic)
	defer freeTopic()
	cSub, freeSub := cString(subscription)
	defer freeSub()
	var cErr *C.char
	if C.encore_test_settle_delivery(rt.h, cID, cTopic, cSub, cBool(handled), &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// TestSetSecret gives the secret name a value for the test id.
func TestSetSecret(id, name string, value []byte) error {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var cErr *C.char
	if C.encore_test_set_secret(rt.h, cID, cName, bytesPtr(value), C.size_t(len(value)), &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// TestSetConfig gives the config name a value for the test id. value is JSON, checked against the config's
// schema. It returns the value as the runtime holds it, with a placeholder
// where each secret field goes, as ConfigGet does.
func TestSetConfig(id, name string, value []byte) ([]byte, error) {
	rt := Get()
	cID, freeID := cString(id)
	defer freeID()
	cName, free := cString(name)
	defer free()
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_set_config(rt.h, cID, cName, bytesPtr(value), C.size_t(len(value)), &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// A process whose tests are system tests runs against its app's test
// session: the calls below are for those. See the core's system_test.

var (
	testSystemOnce sync.Once
	testSystem     bool
)

// TestSystem reports whether the process's tests are system tests: the core
// runs against its app's test session. It does not change while the process
// runs.
func TestSystem() bool {
	testSystemOnce.Do(func() {
		testSystem = C.encore_test_system(Get().h) == 1
	})
	return testSystem
}

// TestSystemURL is the URL of the gateway or frontend name in the test
// session the process's system tests run against.
func TestSystemURL(name string) (string, error) {
	rt := Get()
	cName, free := cString(name)
	defer free()
	var out *C.char
	var cErr *C.char
	if C.encore_test_system_url(rt.h, cName, &out, &cErr) != C.ENCORE_OK {
		return "", goErr(cErr)
	}
	return goStringFree(out), nil
}

// TestCarried is what a system test's calls and messages carry of the test.
type TestCarried struct {
	// Field is the value of the Request Context field encore-test, in a
	// field's wire form.
	Field string
	// Headers are what a call made for the test carries, names in lowercase:
	// the field's header, and the test's span as traceparent and tracestate.
	Headers [][2]string
	// Span is the test's own span, which what is done for the test with no
	// span of its own continues. Invalid where the process records no spans.
	Span trace.SpanContext
}

// TestCarry is what the calls and messages of the test id carry of it, or
// nil for a test that is no system test, which carries nothing.
func TestCarry(id string) (*TestCarried, error) {
	rt := Get()
	cID, free := cString(id)
	defer free()
	var found C.int
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_carried(rt.h, cID, &found, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	if found != 1 {
		return nil, nil
	}
	return decodeTestCarried(bufBytes(out))
}

// decodeTestCarried reads what the core says a test carries.
func decodeTestCarried(data []byte) (*TestCarried, error) {
	var wire struct {
		Field      string      `json:"field"`
		Headers    [][2]string `json:"headers"`
		Context    []byte      `json:"context"`
		Tracestate string      `json:"tracestate"`
	}
	if err := json.Unmarshal(data, &wire); err != nil {
		return nil, fmt.Errorf("encore: what the runtime's test carries: %w", err)
	}
	return &TestCarried{
		Field:   wire.Field,
		Headers: wire.Headers,
		Span:    withTraceState(remoteSpanContext(wire.Context), wire.Tracestate),
	}, nil
}

// TestSettled waits until nothing the tests set in motion is still running
// or queued in the test session the system test id runs against, for at
// most timeout, or the core's own limit for 0. It blocks until the session
// answers; the error of an app that did not settle says what was still under
// way.
func TestSettled(id string, timeout time.Duration) error {
	rt := Get()
	cID, free := cString(id)
	defer free()
	var cErr *C.char
	if C.encore_test_settled(rt.h, cID, timeoutMillis(timeout), &cErr) != C.ENCORE_OK {
		return goErr(cErr)
	}
	return nil
}

// TestTelemetry is what the test session recorded for the system test id so
// far, as the core's JSON of it: once the session has settled, as
// TestSettled waits for with timeout, if settle. It blocks until the session
// answers.
func TestTelemetry(id string, settle bool, timeout time.Duration) ([]byte, error) {
	rt := Get()
	cID, free := cString(id)
	defer free()
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_telemetry(rt.h, cID, cBool(settle), timeoutMillis(timeout), &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// TestBrowser is the browser of the system test id, which the test session
// runs for it, as the core's JSON of it (ws_endpoint, urls, recording,
// steps_url):
// started the first time the test asks. options is JSON of how the test
// wants it (record, args, width, height), or empty. It blocks until the
// browser has started.
func TestBrowser(id string, options string) ([]byte, error) {
	rt := Get()
	cID, free := cString(id)
	defer free()
	cOptions, freeOptions := cString(options)
	defer freeOptions()
	var out C.EncoreBuf
	var cErr *C.char
	if C.encore_test_browser(rt.h, cID, cOptions, &out, &cErr) != C.ENCORE_OK {
		return nil, goErr(cErr)
	}
	return bufBytes(out), nil
}

// timeoutMillis is timeout as the core takes it: in milliseconds, at least
// one for a timeout that is set, and 0 for one that is not.
func timeoutMillis(timeout time.Duration) C.uint64_t {
	if timeout <= 0 {
		return 0
	}
	return C.uint64_t(max(timeout.Milliseconds(), 1))
}

// TestOutcome is how a test ended, as its runner says.
type TestOutcome int

const (
	TestPassed  TestOutcome = C.ENCORE_TEST_OUTCOME_PASSED
	TestFailed  TestOutcome = C.ENCORE_TEST_OUTCOME_FAILED
	TestSkipped TestOutcome = C.ENCORE_TEST_OUTCOME_SKIPPED
)

// TestSetOutcome says how the system test id ended, for its session to
// record when the test ends: call it before TestEnd. It does nothing for a
// test that is no system test.
func TestSetOutcome(id string, outcome TestOutcome) {
	rt := Get()
	cID, free := cString(id)
	defer free()
	C.encore_test_set_outcome(rt.h, cID, C.int(outcome))
}
