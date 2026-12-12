-- At-most-once dispatch. Do not expire an ambiguous, interrupted delivery.
CREATE TABLE webhook_delivery (
 channel TEXT NOT NULL, bot TEXT NOT NULL, delivery INTEGER NOT NULL,
 claimed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
 PRIMARY KEY(channel,bot,delivery)
) WITHOUT ROWID;
