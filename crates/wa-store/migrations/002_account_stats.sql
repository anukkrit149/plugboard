-- 002_account_stats: per-account counts for `status` and the dashboard.

-- Covers every column the count queries read, so totals, received-today, and
-- the last message time come from the index without visiting message rows.
CREATE INDEX messages_account_ts ON messages(account, ts_ms, from_me, origin, state);
