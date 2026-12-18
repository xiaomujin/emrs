-- 0007_media_identity down：在 MySQL 同一条原子 ALTER 中先 ADD 原版全局唯一索引，
-- 再 DROP 新索引；存在跨库重复时 ADD 失败，现有约束与数据原样保留。
ALTER TABLE item
    ADD UNIQUE INDEX unx_item_movie_tmdb ((CASE WHEN type = 'movie' AND tmdb_id IS NOT NULL THEN tmdb_id END)),
    ADD UNIQUE INDEX unx_item_series_tmdb ((CASE WHEN type = 'series' AND tmdb_id IS NOT NULL THEN tmdb_id END)),
    DROP INDEX unx_item_library_movie_tmdb,
    DROP INDEX unx_item_library_series_tmdb;

DROP INDEX idx_media_source_origin_path ON media_source;
ALTER TABLE media_source
    DROP COLUMN origin_size,
    DROP COLUMN origin_mtime_ns,
    DROP COLUMN origin_path;
