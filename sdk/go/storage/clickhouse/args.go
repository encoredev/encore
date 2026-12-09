package clickhouse

import (
	"fmt"
	"slices"
	"strconv"
	"time"
)

// Param binds a named query parameter declared as {name:Type} in SQL:
//
//	db.Query(ctx, "SELECT * FROM events WHERE id = {id:UUID}", clickhouse.Param("id", id))
//
// ClickHouse parses the value according to the declared SQL type. Supported Go
// value conversions:
//
//   - nil (including nil pointers, slices, and maps): NULL (requires Nullable(T))
//   - bool, signed/unsigned integers, float32, float64
//   - string and []byte (String bytes)
//   - time.Time: microsecond UTC instant (UTC date for Date/Date32; whole
//     seconds for DateTime)
//   - [16]byte (raw UUID bytes) and [encoding.TextMarshaler] implementations
//   - net.IP and netip.Addr
//   - *big.Int (Int128/Int256 and unsigned equivalents)
//   - jsontext.Value / json.RawMessage (raw JSON text)
//   - slices and arrays (Array or Tuple) and maps (Map)
//   - pointers (dereferenced)
//   - [database/sql/driver.Valuer] implementations
//
// Pass Decimal values as strings to preserve exact precision.
func Param(name string, value any) NamedParam {
	return NamedParam{Name: name, Value: value}
}

// NamedParam pairs a parameter name and value for a ClickHouse query. Create
// one with [Param].
type NamedParam struct {
	Name  string
	Value any
}

// Settings specifies per-call ClickHouse server settings (for example,
// Settings{"max_execution_time": 10}). Values may be strings, bools (sent as 1
// or 0), numbers, or time.Duration (sent in seconds). Unknown settings return
// a server error.
//
// Pass Settings among query args or as an [InsertOption].
type Settings map[string]any

func (s Settings) applyInsert(o *insertOptions) {
	o.settings = mergeSettings(o.settings, s)
}

// QueryID sets an explicit ClickHouse query ID (visible in system.query_log
// and system.processes) instead of a server-generated ID. Pass it among query
// args or as an [InsertOption].
func QueryID(id string) InsertOption {
	return queryID(id)
}

type queryID string

func (q queryID) applyInsert(o *insertOptions) { o.queryID = string(q) }

// InsertOption configures [Database.Insert]. Available options are [Settings]
// and [QueryID].
type InsertOption interface {
	applyInsert(*insertOptions)
}

type insertOptions struct {
	settings Settings
	queryID  string
}

func mergeSettings(into, s Settings) Settings {
	if into == nil {
		into = Settings{}
	}
	for k, v := range s {
		into[k] = v
	}
	return into
}

// args holds the encoded parameters, settings, and query ID for a call.
type args struct {
	params   []byte
	settings []byte
	queryID  string
}

func parseArgs(in []any) (args, error) {
	var (
		out      args
		settings Settings
		names    = map[string]bool{}
		params   = newEncoder()
		count    uint32
	)
	params.u32(0) // placeholder for parameter count
	for i, a := range in {
		switch a := a.(type) {
		case NamedParam:
			if err := addParam(params, names, a); err != nil {
				return args{}, err
			}
			count++
		case *NamedParam:
			if err := addParam(params, names, *a); err != nil {
				return args{}, err
			}
			count++
		case Settings:
			settings = mergeSettings(settings, a)
		case queryID:
			out.queryID = string(a)
		default:
			return args{}, invalid(fmt.Sprintf(
				"argument %d has type %T, expected a named parameter: declare {name:Type} in the query "+
					"and pass clickhouse.Param(\"name\", value)", i, a))
		}
	}
	if count > 0 {
		params.setU32(0, count)
		out.params = params.b
	}
	var err error
	if out.settings, err = encodeSettings(settings); err != nil {
		return args{}, err
	}
	return out, nil
}

func addParam(e *encoder, names map[string]bool, p NamedParam) error {
	if p.Name == "" {
		return invalid("parameter name cannot be empty")
	}
	if names[p.Name] {
		return invalid(fmt.Sprintf("duplicate parameter %q", p.Name))
	}
	names[p.Name] = true
	e.str(p.Name)
	if err := e.value(p.Value); err != nil {
		return invalid(fmt.Sprintf("parameter %q: %v", p.Name, err))
	}
	return nil
}

// encodeSettings encodes s sorted by setting name, returning nil when empty.
func encodeSettings(s Settings) ([]byte, error) {
	if len(s) == 0 {
		return nil, nil
	}
	names := make([]string, 0, len(s))
	for k := range s {
		names = append(names, k)
	}
	slices.Sort(names)
	e := newEncoder()
	e.u32(uint32(len(names)))
	for _, k := range names {
		v, err := settingText(s[k])
		if err != nil {
			return nil, invalid(fmt.Sprintf("setting %q: %v", k, err))
		}
		e.str(k)
		e.str(v)
	}
	return e.b, nil
}

func settingText(v any) (string, error) {
	switch v := v.(type) {
	case string:
		return v, nil
	case bool:
		if v {
			return "1", nil
		}
		return "0", nil
	case time.Duration:
		return strconv.FormatFloat(v.Seconds(), 'f', -1, 64), nil
	case int, int8, int16, int32, int64, uint, uint8, uint16, uint32, uint64:
		return fmt.Sprint(v), nil
	case float32:
		return strconv.FormatFloat(float64(v), 'f', -1, 32), nil
	case float64:
		return strconv.FormatFloat(v, 'f', -1, 64), nil
	case fmt.Stringer:
		return v.String(), nil
	}
	return "", fmt.Errorf("unsupported setting value type %T (expected string, bool, number, or duration)", v)
}
