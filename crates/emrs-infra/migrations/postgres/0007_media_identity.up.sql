-- 0007_media_identity: media_source 来源指纹列 + item TMDB 唯一性限定到库内
-- PostgreSQL：新增列全部可空，旧行不回填、不猜测 STRM 来源路径。

ALTER TABLE media_source ADD COLUMN origin_path TEXT;
ALTER TABLE media_source ADD COLUMN origin_mtime_ns BIGINT;
ALTER TABLE media_source ADD COLUMN origin_size BIGINT;
CREATE INDEX idx_media_source_origin_path ON media_source (origin_path);

-- 电影/剧集 TMDB 改为每库每类型唯一：先建新索引，再移除旧全局索引。
CREATE UNIQUE INDEX unx_item_library_movie_tmdb
    ON item (library_id, tmdb_id) WHERE type = 'movie' AND tmdb_id IS NOT NULL;
CREATE UNIQUE INDEX unx_item_library_series_tmdb
    ON item (library_id, tmdb_id) WHERE type = 'series' AND tmdb_id IS NOT NULL;
DROP INDEX IF EXISTS unx_item_movie_tmdb;
DROP INDEX IF EXISTS unx_item_series_tmdb;
