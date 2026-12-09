package postgres

import (
	"context"
	"testing"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Declaring a database must not reach the runtime: it happens at package
// init, where the runtime may not exist.
func TestDeclaringDoesNotOpen(t *testing.T) {
	db := NewDatabase("declared", DatabaseConfig{})
	if Named("declared") != db {
		t.Fatal("Named returned a different Database than NewDatabase")
	}
	_ = db.Read()
	if db.pool != nil {
		t.Fatal("the pool opened before first use")
	}
}

// An unknown isolation level fails before reaching the runtime.
func TestBeginTxRefusesUnknownIsolation(t *testing.T) {
	db := NewDatabase("unknown-isolation", DatabaseConfig{})
	if _, err := db.BeginTx(context.Background(), TxOptions{Isolation: 7}); err == nil {
		t.Fatal("BeginTx with isolation 7 succeeded")
	}
	if db.pool != nil {
		t.Fatal("the pool opened for an invalid transaction")
	}
}

// Every isolation level has the runtime's.
func TestIsolationLevelsAreTheRuntimes(t *testing.T) {
	for level, want := range map[IsolationLevel]sdkcore.PostgresIsolation{
		DefaultIsolation: sdkcore.PostgresIsolationDefault,
		ReadCommitted:    sdkcore.PostgresIsolationReadCommitted,
		RepeatableRead:   sdkcore.PostgresIsolationRepeatableRead,
		Serializable:     sdkcore.PostgresIsolationSerializable,
	} {
		got, err := TxOptions{Isolation: level, ReadOnly: true}.core()
		if err != nil || got.Isolation != want || !got.ReadOnly || got.Deferrable {
			t.Errorf("%d: %+v, %v", level, got, err)
		}
	}
}
