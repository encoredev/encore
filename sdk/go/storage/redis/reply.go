package redis

import (
	"fmt"
	"strconv"
)

// Reply holds the response from a Redis command or any error that occurred.
// Use typed accessors such as [Reply.Text], [Reply.Int64], or [Reply.TextMap]
// to decode the value; each accessor returns the command's error on failure,
// or [ErrNil] if Redis replied nil.
type Reply struct {
	v   any
	err error
}

// errReply is a reply that failed with err.
func errReply(err error) Reply { return Reply{err: err} }

// Err returns any error from running the command. A nil reply is not an error.
func (r Reply) Err() error {
	if r.err != nil {
		return r.err
	}
	if e, ok := r.v.(*ServerError); ok {
		return e
	}
	return nil
}

// IsNil reports whether the command succeeded with a nil reply.
func (r Reply) IsNil() bool { return r.Err() == nil && r.v == nil }

// value is the reply's value, or why there is none to convert.
func (r Reply) value() (any, error) {
	if err := r.Err(); err != nil {
		return nil, err
	}
	if r.v == nil {
		return nil, ErrNil
	}
	return r.v, nil
}

// Value decodes the reply into plain Go values: nil, int64, float64, bool,
// string, []any, or map[string]any.
func (r Reply) Value() (any, error) {
	if err := r.Err(); err != nil {
		return nil, err
	}
	return plain(r.v), nil
}

func plain(v any) any {
	switch v := v.(type) {
	case []byte:
		return string(v)
	case status:
		return string(v)
	case bigNumber:
		return string(v)
	case []any:
		out := make([]any, len(v))
		for i, item := range v {
			out[i] = plain(item)
		}
		return out
	case pairs:
		out := make(map[string]any, len(v))
		for _, p := range v {
			k, _ := text(p[0])
			out[k] = plain(p[1])
		}
		return out
	default:
		return v
	}
}

func typeErr(v any, want string) error {
	return fmt.Errorf("redis: cannot read %s reply as %s", kindOf(v), want)
}

func kindOf(v any) string {
	switch v.(type) {
	case nil:
		return "nil"
	case int64:
		return "integer"
	case float64:
		return "double"
	case bool:
		return "boolean"
	case []byte:
		return "bulk string"
	case status:
		return "status"
	case bigNumber:
		return "big number"
	case []any:
		return "array"
	case pairs:
		return "map"
	case *ServerError:
		return "error"
	default:
		return fmt.Sprintf("%T", v)
	}
}

// Text returns the reply as a string, formatting numeric replies as decimal strings.
func (r Reply) Text() (string, error) {
	v, err := r.value()
	if err != nil {
		return "", err
	}
	return text(v)
}

func text(v any) (string, error) {
	switch v := v.(type) {
	case []byte:
		return string(v), nil
	case status:
		return string(v), nil
	case bigNumber:
		return string(v), nil
	case int64:
		return strconv.FormatInt(v, 10), nil
	case float64:
		return strconv.FormatFloat(v, 'f', -1, 64), nil
	case nil:
		return "", ErrNil
	case *ServerError:
		return "", v
	default:
		return "", typeErr(v, "text")
	}
}

// Bytes returns the reply as a byte slice.
func (r Reply) Bytes() ([]byte, error) {
	v, err := r.value()
	if err != nil {
		return nil, err
	}
	if b, ok := v.([]byte); ok {
		return b, nil
	}
	s, err := text(v)
	return []byte(s), err
}

// Int64 returns the reply as an int64, parsing string replies as base-10 integers.
func (r Reply) Int64() (int64, error) {
	v, err := r.value()
	if err != nil {
		return 0, err
	}
	return int64Of(v)
}

func int64Of(v any) (int64, error) {
	switch v := v.(type) {
	case int64:
		return v, nil
	case []byte, status, bigNumber:
		s, _ := text(v)
		n, err := strconv.ParseInt(s, 10, 64)
		if err != nil {
			return 0, fmt.Errorf("redis: %q is not an integer", s)
		}
		return n, nil
	case nil:
		return 0, ErrNil
	case *ServerError:
		return 0, v
	default:
		return 0, typeErr(v, "an integer")
	}
}

// Float64 returns the reply as a float64, parsing string replies as floating-point numbers.
func (r Reply) Float64() (float64, error) {
	v, err := r.value()
	if err != nil {
		return 0, err
	}
	return float64Of(v)
}

func float64Of(v any) (float64, error) {
	switch v := v.(type) {
	case float64:
		return v, nil
	case int64:
		return float64(v), nil
	case []byte, status, bigNumber:
		s, _ := text(v)
		n, err := strconv.ParseFloat(s, 64)
		if err != nil {
			return 0, fmt.Errorf("redis: %q is not a number", s)
		}
		return n, nil
	case nil:
		return 0, ErrNil
	case *ServerError:
		return 0, v
	default:
		return 0, typeErr(v, "a number")
	}
}

// Bool returns the reply as a boolean. Non-zero integers and the status "OK"
// evaluate to true.
func (r Reply) Bool() (bool, error) {
	v, err := r.value()
	if err != nil {
		return false, err
	}
	return boolOf(v)
}

func boolOf(v any) (bool, error) {
	switch v := v.(type) {
	case bool:
		return v, nil
	case int64:
		return v != 0, nil
	case status:
		return v == "OK", nil
	case []byte:
		switch string(v) {
		case "1", "true":
			return true, nil
		case "0", "false":
			return false, nil
		}
		return false, fmt.Errorf("redis: %q is not a boolean", v)
	case nil:
		return false, ErrNil
	case *ServerError:
		return false, v
	default:
		return false, typeErr(v, "a boolean")
	}
}

// Replies returns the elements of an array reply as individual [Reply] values.
func (r Reply) Replies() ([]Reply, error) {
	items, err := r.array()
	if err != nil {
		return nil, err
	}
	out := make([]Reply, len(items))
	for i, item := range items {
		out[i] = Reply{v: item}
	}
	return out, nil
}

func (r Reply) array() ([]any, error) {
	v, err := r.value()
	if err != nil {
		return nil, err
	}
	return arrayOf(v)
}

func arrayOf(v any) ([]any, error) {
	switch v := v.(type) {
	case []any:
		return v, nil
	case pairs:
		// A map read as an array is its keys and values in turn, as RESP2
		// sends one.
		out := make([]any, 0, 2*len(v))
		for _, p := range v {
			out = append(out, p[0], p[1])
		}
		return out, nil
	case *ServerError:
		return nil, v
	default:
		return nil, typeErr(v, "an array")
	}
}

// listOf converts each element of an array reply.
func listOf[T any](r Reply, conv func(any) (T, error)) ([]T, error) {
	items, err := r.array()
	if err != nil {
		return nil, err
	}
	out := make([]T, len(items))
	for i, item := range items {
		if out[i], err = conv(item); err != nil {
			return nil, err
		}
	}
	return out, nil
}

// Texts returns an array reply as a slice of strings. If any element is nil,
// Texts returns [ErrNil]; use [Reply.OptionalTexts] to preserve missing elements.
func (r Reply) Texts() ([]string, error) { return listOf(r, text) }

// OptionalTexts returns an array reply as a slice of string pointers, with nil
// entries for missing keys or fields (as returned by Mget and Hmget).
func (r Reply) OptionalTexts() ([]*string, error) {
	return listOf(r, func(v any) (*string, error) {
		if v == nil {
			return nil, nil
		}
		s, err := text(v)
		return &s, err
	})
}

// Int64s returns an array reply as a slice of int64 values.
func (r Reply) Int64s() ([]int64, error) { return listOf(r, int64Of) }

// Float64s returns an array reply as a slice of float64 values.
func (r Reply) Float64s() ([]float64, error) { return listOf(r, float64Of) }

// Bools returns an array reply as a slice of booleans.
func (r Reply) Bools() ([]bool, error) { return listOf(r, boolOf) }

// TextMap returns a map reply (or a flat alternating key-value array reply,
// such as from Hgetall) as a map[string]string.
func (r Reply) TextMap() (map[string]string, error) {
	items, err := r.array()
	if err != nil {
		return nil, err
	}
	if len(items)%2 != 0 {
		return nil, fmt.Errorf("redis: expected an even number of elements for map reply, got %d", len(items))
	}
	out := make(map[string]string, len(items)/2)
	for i := 0; i < len(items); i += 2 {
		k, err := text(items[i])
		if err != nil {
			return nil, err
		}
		v, err := text(items[i+1])
		if err != nil {
			return nil, err
		}
		out[k] = v
	}
	return out, nil
}

// ScoredMember represents a sorted set member and its score.
type ScoredMember struct {
	Member string
	Score  float64
}

// ScoredMembers decodes a sorted set reply containing members and scores, such
// as from ZrangeWithscores or Zpopmin.
func (r Reply) ScoredMembers() ([]ScoredMember, error) {
	items, err := r.array()
	if err != nil {
		return nil, err
	}
	return scoredMembers(items)
}

func scoredMembers(items []any) ([]ScoredMember, error) {
	// RESP3 sends each member as a pair; RESP2 sends them flat, in turn.
	if len(items) > 0 {
		if _, nested := items[0].([]any); nested {
			out := make([]ScoredMember, len(items))
			for i, item := range items {
				pair, ok := item.([]any)
				if !ok || len(pair) != 2 {
					return nil, typeErr(item, "a member and its score")
				}
				m, err := scoredMember(pair[0], pair[1])
				if err != nil {
					return nil, err
				}
				out[i] = m
			}
			return out, nil
		}
	}
	if len(items)%2 != 0 {
		return nil, fmt.Errorf("redis: expected an even number of elements for scored members, got %d", len(items))
	}
	out := make([]ScoredMember, len(items)/2)
	for i := range out {
		m, err := scoredMember(items[2*i], items[2*i+1])
		if err != nil {
			return nil, err
		}
		out[i] = m
	}
	return out, nil
}

func scoredMember(member, score any) (ScoredMember, error) {
	m, err := text(member)
	if err != nil {
		return ScoredMember{}, err
	}
	s, err := float64Of(score)
	if err != nil {
		return ScoredMember{}, err
	}
	return ScoredMember{Member: m, Score: s}, nil
}

// FieldValue represents a hash field and its value.
type FieldValue struct {
	Field string
	Value string
}

// StreamEntry represents a single entry in a Redis stream.
type StreamEntry struct {
	ID     string
	Fields map[string]string
}

// StreamEntries decodes a list of stream entries, as returned by Xrange,
// Xrevrange, and Xclaim.
func (r Reply) StreamEntries() ([]StreamEntry, error) {
	return listOf(r, streamEntry)
}

func streamEntry(v any) (StreamEntry, error) {
	parts, err := arrayOf(v)
	if err != nil {
		return StreamEntry{}, err
	}
	if len(parts) != 2 {
		return StreamEntry{}, typeErr(v, "a stream entry")
	}
	id, err := text(parts[0])
	if err != nil {
		return StreamEntry{}, err
	}
	fields, err := Reply{v: parts[1]}.TextMap()
	if err != nil {
		return StreamEntry{}, err
	}
	return StreamEntry{ID: id, Fields: fields}, nil
}

// Stream holds entries read from a single Redis stream.
type Stream struct {
	Key     string
	Entries []StreamEntry
}

// Streams decodes entries read across one or more streams, as returned by
// Xread and XreadGroup. Returns nil, nil if no entries were available.
func (r Reply) Streams() ([]Stream, error) {
	if r.IsNil() {
		return nil, nil
	}
	v, err := r.value()
	if err != nil {
		return nil, err
	}
	var items [][2]any
	switch v := v.(type) {
	case pairs:
		items = v
	default:
		arr, err := arrayOf(v)
		if err != nil {
			return nil, err
		}
		for _, item := range arr {
			parts, err := arrayOf(item)
			if err != nil {
				return nil, err
			}
			if len(parts) != 2 {
				return nil, typeErr(item, "a stream and its entries")
			}
			items = append(items, [2]any{parts[0], parts[1]})
		}
	}
	out := make([]Stream, len(items))
	for i, item := range items {
		key, err := text(item[0])
		if err != nil {
			return nil, err
		}
		entries, err := Reply{v: item[1]}.StreamEntries()
		if err != nil {
			return nil, err
		}
		out[i] = Stream{Key: key, Entries: entries}
	}
	return out, nil
}

// StreamPending summarizes unacknowledged entries in a stream consumer group,
// as returned by Xpending.
type StreamPending struct {
	// Count is the total number of pending entries.
	Count int64
	// Lowest and Highest are the smallest and largest pending entry IDs, or
	// empty if no entries are pending.
	Lowest, Highest string
	// Consumers lists each consumer with pending entries and its pending count.
	Consumers []StreamPendingConsumer
}

// StreamPendingConsumer holds a consumer name and its count of pending entries.
type StreamPendingConsumer struct {
	Name    string
	Pending int64
}

// StreamPending decodes the reply from Xpending.
func (r Reply) StreamPending() (StreamPending, error) {
	parts, err := r.array()
	if err != nil {
		return StreamPending{}, err
	}
	if len(parts) != 4 {
		return StreamPending{}, typeErr(r.v, "a pending summary")
	}
	var out StreamPending
	if out.Count, err = int64Of(parts[0]); err != nil {
		return StreamPending{}, err
	}
	if out.Count == 0 {
		return out, nil
	}
	if out.Lowest, err = text(parts[1]); err != nil {
		return StreamPending{}, err
	}
	if out.Highest, err = text(parts[2]); err != nil {
		return StreamPending{}, err
	}
	consumers, err := arrayOf(parts[3])
	if err != nil {
		return StreamPending{}, err
	}
	for _, c := range consumers {
		pair, err := arrayOf(c)
		if err != nil || len(pair) != 2 {
			return StreamPending{}, typeErr(c, "a consumer and its count")
		}
		name, err := text(pair[0])
		if err != nil {
			return StreamPending{}, err
		}
		n, err := int64Of(pair[1])
		if err != nil {
			return StreamPending{}, err
		}
		out.Consumers = append(out.Consumers, StreamPendingConsumer{Name: name, Pending: n})
	}
	return out, nil
}

// StreamInfo holds metadata about a stream, as returned by XinfoStream.
type StreamInfo struct {
	Length          int64
	RadixTreeKeys   int64
	RadixTreeNodes  int64
	Groups          int64
	LastGeneratedID string
	// FirstEntry and LastEntry are nil if the stream is empty.
	FirstEntry *StreamEntry
	LastEntry  *StreamEntry
}

// StreamInfo decodes the reply from XinfoStream.
func (r Reply) StreamInfo() (StreamInfo, error) {
	items, err := r.array()
	if err != nil {
		return StreamInfo{}, err
	}
	var out StreamInfo
	for i := 0; i+1 < len(items); i += 2 {
		name, err := text(items[i])
		if err != nil {
			return StreamInfo{}, err
		}
		v := items[i+1]
		switch name {
		case "length":
			out.Length, err = int64Of(v)
		case "radix-tree-keys":
			out.RadixTreeKeys, err = int64Of(v)
		case "radix-tree-nodes":
			out.RadixTreeNodes, err = int64Of(v)
		case "groups":
			out.Groups, err = int64Of(v)
		case "last-generated-id":
			out.LastGeneratedID, err = text(v)
		case "first-entry", "last-entry":
			if v == nil {
				continue
			}
			var entry StreamEntry
			if entry, err = streamEntry(v); err == nil {
				if name == "first-entry" {
					out.FirstEntry = &entry
				} else {
					out.LastEntry = &entry
				}
			}
		}
		if err != nil {
			return StreamInfo{}, fmt.Errorf("redis: %s: %w", name, err)
		}
	}
	return out, nil
}

// StreamAutoClaim holds the result of an Xautoclaim command.
type StreamAutoClaim struct {
	// Next is the start ID to pass to the next Xautoclaim call, or "0-0" when
	// scanning pending entries is complete.
	Next string
	// Claimed contains the entries now owned by the consumer.
	Claimed []StreamEntry
	// Deleted lists IDs of pending entries that no longer exist in the stream.
	Deleted []string
}

// StreamAutoClaim decodes the reply from Xautoclaim.
func (r Reply) StreamAutoClaim() (StreamAutoClaim, error) {
	parts, err := r.array()
	if err != nil {
		return StreamAutoClaim{}, err
	}
	if len(parts) < 2 {
		return StreamAutoClaim{}, typeErr(r.v, "an autoclaim reply")
	}
	var out StreamAutoClaim
	if out.Next, err = text(parts[0]); err != nil {
		return StreamAutoClaim{}, err
	}
	if out.Claimed, err = (Reply{v: parts[1]}).StreamEntries(); err != nil {
		return StreamAutoClaim{}, err
	}
	if len(parts) > 2 {
		if out.Deleted, err = (Reply{v: parts[2]}).Texts(); err != nil {
			return StreamAutoClaim{}, err
		}
	}
	return out, nil
}

// GeoPosition represents a geographic coordinate.
type GeoPosition struct {
	Longitude float64
	Latitude  float64
}

func geoPosition(v any) (GeoPosition, error) {
	parts, err := arrayOf(v)
	if err != nil {
		return GeoPosition{}, err
	}
	if len(parts) != 2 {
		return GeoPosition{}, typeErr(v, "a position")
	}
	lon, err := float64Of(parts[0])
	if err != nil {
		return GeoPosition{}, err
	}
	lat, err := float64Of(parts[1])
	if err != nil {
		return GeoPosition{}, err
	}
	return GeoPosition{Longitude: lon, Latitude: lat}, nil
}

// GeoPositions decodes member coordinates from GeoPos, with nil entries for
// missing members.
func (r Reply) GeoPositions() ([]*GeoPosition, error) {
	return listOf(r, func(v any) (*GeoPosition, error) {
		if v == nil {
			return nil, nil
		}
		pos, err := geoPosition(v)
		return &pos, err
	})
}

// GeoRadiusResult represents a member matched by a geospatial radius search.
type GeoRadiusResult struct {
	Name string
	// Dist is the distance from the search center when [RadiusOptions.WithDist]
	// is set, or nil otherwise.
	Dist *float64
	// Hash is the member's geohash integer when [RadiusOptions.WithHash] is set,
	// or nil otherwise.
	Hash *int64
	// Coord is the member's coordinates when [RadiusOptions.WithCoord] is set,
	// or nil otherwise.
	Coord *GeoPosition
}

// GeoRadius decodes matching members from GeoRadius and GeoRadiusByMember.
func (r Reply) GeoRadius() ([]GeoRadiusResult, error) {
	return listOf(r, func(v any) (GeoRadiusResult, error) {
		// A plain name without any of WITHDIST, WITHHASH and WITHCOORD;
		// otherwise the name, then what was asked for, which the types tell
		// apart: the distance a string, the hash an integer, the position an
		// array.
		parts, ok := v.([]any)
		if !ok {
			name, err := text(v)
			return GeoRadiusResult{Name: name}, err
		}
		if len(parts) == 0 {
			return GeoRadiusResult{}, typeErr(v, "a search result")
		}
		name, err := text(parts[0])
		if err != nil {
			return GeoRadiusResult{}, err
		}
		out := GeoRadiusResult{Name: name}
		for _, part := range parts[1:] {
			switch part := part.(type) {
			case int64:
				out.Hash = &part
			case []any:
				pos, err := geoPosition(part)
				if err != nil {
					return GeoRadiusResult{}, err
				}
				out.Coord = &pos
			default:
				dist, err := float64Of(part)
				if err != nil {
					return GeoRadiusResult{}, err
				}
				out.Dist = &dist
			}
		}
		return out, nil
	})
}

// Popped holds the result of a blocking single-element list pop, with the
// database prefix stripped from Key.
type Popped struct {
	Key   string
	Value Reply
}

// PoppedMany holds the result of a blocking multi-element list pop, in popped order.
type PoppedMany struct {
	Key    string
	Values []Reply
}

// PoppedScored holds the result of a blocking single-member sorted set pop.
type PoppedScored struct {
	Key    string
	Member Reply
	Score  float64
}

// PoppedScoredMany holds the result of a blocking multi-member sorted set pop.
type PoppedScoredMany struct {
	Key     string
	Members []ScoredMember
}

// popParts is the n parts of a pop's reply, or nil for the nil reply of a
// timeout.
func (r Reply) popParts(n int) ([]any, error) {
	if r.IsNil() {
		return nil, nil
	}
	parts, err := r.array()
	if err != nil {
		return nil, err
	}
	if len(parts) != n {
		return nil, fmt.Errorf("redis: expected %d values in pop reply, got %d", n, len(parts))
	}
	return parts, nil
}

// Popped decodes the reply from Blpop or Brpop. Returns nil, nil on timeout.
func (r Reply) Popped() (*Popped, error) {
	parts, err := r.popParts(2)
	if parts == nil || err != nil {
		return nil, err
	}
	key, err := text(parts[0])
	if err != nil {
		return nil, err
	}
	return &Popped{Key: key, Value: Reply{v: parts[1]}}, nil
}

// PoppedMany decodes the reply from Blmpop. Returns nil, nil on timeout.
func (r Reply) PoppedMany() (*PoppedMany, error) {
	parts, err := r.popParts(2)
	if parts == nil || err != nil {
		return nil, err
	}
	key, err := text(parts[0])
	if err != nil {
		return nil, err
	}
	values, err := Reply{v: parts[1]}.Replies()
	if err != nil {
		return nil, err
	}
	return &PoppedMany{Key: key, Values: values}, nil
}

// PoppedScored decodes the reply from Bzpopmin or Bzpopmax. Returns nil, nil on timeout.
func (r Reply) PoppedScored() (*PoppedScored, error) {
	parts, err := r.popParts(3)
	if parts == nil || err != nil {
		return nil, err
	}
	key, err := text(parts[0])
	if err != nil {
		return nil, err
	}
	score, err := float64Of(parts[2])
	if err != nil {
		return nil, err
	}
	return &PoppedScored{Key: key, Member: Reply{v: parts[1]}, Score: score}, nil
}

// PoppedScoredMany decodes the reply from Bzmpop. Returns nil, nil on timeout.
func (r Reply) PoppedScoredMany() (*PoppedScoredMany, error) {
	parts, err := r.popParts(2)
	if parts == nil || err != nil {
		return nil, err
	}
	key, err := text(parts[0])
	if err != nil {
		return nil, err
	}
	members, err := Reply{v: parts[1]}.ScoredMembers()
	if err != nil {
		return nil, err
	}
	return &PoppedScoredMany{Key: key, Members: members}, nil
}
