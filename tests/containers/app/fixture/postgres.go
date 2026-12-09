package fixture

import (
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"time"
)

// query runs one simple query on db and returns the first column of the
// first row. Just enough of the Postgres protocol for a server that trusts
// its clients, as the infra proxy does.
func query(db database, sql string) (string, error) {
	conn, err := net.DialTimeout("tcp", db.addr, 5*time.Second)
	if err != nil {
		return "", err
	}
	defer conn.Close()
	_ = conn.SetDeadline(time.Now().Add(10 * time.Second))

	startup := binary.BigEndian.AppendUint32(nil, 3<<16)
	for _, s := range []string{"user", db.user, "database", db.name, ""} {
		startup = append(append(startup, s...), 0)
	}
	if _, err := conn.Write(append(binary.BigEndian.AppendUint32(nil, uint32(4+len(startup))), startup...)); err != nil {
		return "", err
	}
	if err := readUntilReady(conn, nil); err != nil {
		return "", err
	}

	q := append([]byte(sql), 0)
	if _, err := conn.Write(append(binary.BigEndian.AppendUint32([]byte{'Q'}, uint32(4+len(q))), q...)); err != nil {
		return "", err
	}
	var value string
	err = readUntilReady(conn, func(tag byte, body []byte) {
		// A DataRow: a column count, then each column's length and bytes.
		if tag == 'D' && value == "" && len(body) >= 6 {
			n := int(int32(binary.BigEndian.Uint32(body[2:6])))
			if n >= 0 && 6+n <= len(body) {
				value = string(body[6 : 6+n])
			}
		}
	})
	return value, err
}

// readUntilReady reads messages up to and including ReadyForQuery, handing
// each to each, and fails on an ErrorResponse.
func readUntilReady(r io.Reader, each func(tag byte, body []byte)) error {
	for {
		var head [5]byte
		if _, err := io.ReadFull(r, head[:]); err != nil {
			return err
		}
		body := make([]byte, binary.BigEndian.Uint32(head[1:])-4)
		if _, err := io.ReadFull(r, body); err != nil {
			return err
		}
		if head[0] == 'E' {
			return fmt.Errorf("the server refused: %q", body)
		}
		if each != nil {
			each(head[0], body)
		}
		if head[0] == 'Z' {
			return nil
		}
	}
}
