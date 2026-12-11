ALTER TABLE public_playlists ADD COLUMN created_at INTEGER;

UPDATE public_playlists AS p
SET created_at = (
    SELECT CASE WHEN json_valid(i.value) THEN
        CASE WHEN json_type(i.value, '$.created_at') = 'integer'
             AND json_extract(i.value, '$.created_at') > 0
             THEN json_extract(i.value, '$.created_at') END
        END
    FROM sync_items AS i
    WHERE i.user_id = p.owner_id AND i.kind = 'playlist'
      AND i.key = p.playlist_id AND i.deleted = 0
);
