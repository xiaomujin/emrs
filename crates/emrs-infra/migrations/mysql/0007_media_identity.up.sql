-- 0007_media_identity: media_source 来源指纹列 + item TMDB 唯一性限定到库内
-- MySQL：新增列全部可空，旧行不回填、不猜测 STRM 来源路径；TEXT 索引限定前缀。

ALTER TABLE media_source
    ADD COLUMN origin_path TEXT NULL,
    ADD COLUMN origin_mtime_ns BIGINT NULL,
    ADD COLUMN origin_size BIGINT NULL;
CREATE INDEX idx_media_source_origin_path ON media_source (origin_path(191));

-- MySQL DDL 非事务：同一条 ALTER 内先 ADD 新唯一索引，再 DROP 旧索引；
-- 任一建索引失败都不会丢失原有唯一约束。
ALTER TABLE item
    ADD UNIQUE INDEX unx_item_library_movie_tmdb (
        (CASE WHEN type = 'movie' AND tmdb_id IS NOT NULL THEN library_id END),
        (CASE WHEN type = 'movie' AND tmdb_id IS NOT NULL THEN tmdb_id END)
    ),
    ADD UNIQUE INDEX unx_item_library_series_tmdb (
        (CASE WHEN type = 'series' AND tmdb_id IS NOT NULL THEN library_id END),
        (CASE WHEN type = 'series' AND tmdb_id IS NOT NULL THEN tmdb_id END)
    ),
    DROP INDEX unx_item_movie_tmdb,
    DROP INDEX unx_item_series_tmdb;
