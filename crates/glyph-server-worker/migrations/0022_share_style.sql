-- Link cards show the playlist's own picture and the sharer's theme colour.
ALTER TABLE shares ADD COLUMN cover TEXT;
ALTER TABLE shares ADD COLUMN color TEXT;
