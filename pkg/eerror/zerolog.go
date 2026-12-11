package eerror

import (
	"encoding/json/jsontext"
	"net"
	"time"

	"github.com/rs/zerolog"
)

// LogWithMeta merges in the metadata from the errors into the log context
func LogWithMeta(evt *zerolog.Event, err error) *zerolog.Event {
	if err == nil {
		return evt
	}

	meta := MetaFrom(err)
	for key, value := range meta {
		switch value := value.(type) {
		case jsontext.Value:
			evt = evt.RawJSON(key, value)
		case error:
			evt = evt.AnErr(key, value)
		case time.Time:
			evt = evt.Time(key, value)
		case time.Duration:
			evt = evt.Dur(key, value)
		case net.IP:
			evt = evt.IPAddr(key, value)
		case net.IPNet:
			evt = evt.IPPrefix(key, value)
		case net.HardwareAddr:
			evt = evt.MACAddr(key, value)
		case string:
			evt = evt.Str(key, value)
		case int:
			evt = evt.Int(key, value)
		case int8:
			evt = evt.Int8(key, value)
		case int16:
			evt = evt.Int16(key, value)
		case int32:
			evt = evt.Int32(key, value)
		case int64:
			evt = evt.Int64(key, value)
		case uint:
			evt = evt.Uint(key, value)
		case uint8:
			evt = evt.Uint8(key, value)
		case uint16:
			evt = evt.Uint16(key, value)
		case uint32:
			evt = evt.Uint32(key, value)
		case uint64:
			evt = evt.Uint64(key, value)
		case float32:
			evt = evt.Float32(key, value)
		case float64:
			evt = evt.Float64(key, value)
		case bool:
			evt = evt.Bool(key, value)
		case []error:
			evt = evt.Errs(key, value)
		case []time.Time:
			evt = evt.Times(key, value)
		case []time.Duration:
			evt = evt.Durs(key, value)
		case []string:
			evt = evt.Strs(key, value)
		case []int:
			evt = evt.Ints(key, value)
		case []int8:
			evt = evt.Ints8(key, value)
		case []int16:
			evt = evt.Ints16(key, value)
		case []int32:
			evt = evt.Ints32(key, value)
		case []int64:
			evt = evt.Ints64(key, value)
		case []uint:
			evt = evt.Uints(key, value)
		case []byte: // uint8 / byte are the same thing so we'll default to bytes
			evt = evt.Bytes(key, value)
		case []uint16:
			evt = evt.Uints16(key, value)
		case []uint32:
			evt = evt.Uints32(key, value)
		case []uint64:
			evt = evt.Uints64(key, value)
		case []float32:
			evt = evt.Floats32(key, value)
		case []float64:
			evt = evt.Floats64(key, value)
		case []bool:
			evt = evt.Bools(key, value)
		default:
			evt = evt.Interface(key, value)
		}
	}
	return evt
}
