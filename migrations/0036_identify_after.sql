-- When a track the identification worker could not place is due for another try, in Unix seconds.
-- NULL = never tried, or tried before this column existed.
--
-- Without it the worker asked for "the first 25 tracks with no acoustid" on every pass, and a track
-- AcoustID has never heard of keeps no acoustid: 25 of those at the front were asked about again
-- every few minutes, and nothing behind them ever had its turn.
--
-- Worker-owned, like `acoustid` itself: a re-index leaves it alone.
ALTER TABLE tracks ADD COLUMN identify_after INTEGER;

-- The worker's recurring query, over the tracks still without an answer only.
CREATE INDEX idx_tracks_identify_due ON tracks (identify_after) WHERE acoustid IS NULL;
