package main

import (
	"context"
	"errors"
)

func (receiver *collector) recordHeartbeat(ctx context.Context, installation string, observedAt int64) (receipt, error) {
	if observedAt <= 0 {
		return receipt{}, errors.New("the server clock cannot record an audit heartbeat")
	}
	tx, err := receiver.db.BeginTx(ctx, nil)
	if err != nil {
		return receipt{}, err
	}
	defer tx.Rollback()
	_, err = tx.ExecContext(ctx, `INSERT INTO audit_heartbeats (installation,last_seen_ms) VALUES (?,?)
		ON CONFLICT (installation) DO UPDATE SET last_seen_ms=excluded.last_seen_ms
		WHERE excluded.last_seen_ms > audit_heartbeats.last_seen_ms`, installation, observedAt)
	if err != nil {
		return receipt{}, err
	}
	head, err := readHead(ctx, tx, installation)
	if err != nil {
		return receipt{}, err
	}
	return head, tx.Commit()
}
