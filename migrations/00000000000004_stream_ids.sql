-- Names cannot be resolved safely after a rename, even if they look like IDs.
UPDATE chat_sessions SET channel_id='zulip-legacy' WHERE channel_id='zulip' AND thread_id IS NOT NULL;
UPDATE scheduled_jobs SET owner_channel_id='zulip-legacy', enabled=0 WHERE owner_channel_id='zulip' AND owner_thread_id IS NOT NULL;
