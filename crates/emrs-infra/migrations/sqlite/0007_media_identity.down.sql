-- 0007_media_identity down：先恢复原版全局 TMDB 唯一索引；若存在跨库重复会自然
-- 报错，并由迁移事务整体回滚，不损失任何数据或新索引。
CREATE UNIQUE INDEX unx_item_movie_tmdb
    ON item (tmdb_id) WHERE type = 'movie' AND tmdb_id IS NOT NULL;
CREATE UNIQUE INDEX unx_item_series_tmdb
    ON item (tmdb_id) WHERE type = 'series' AND tmdb_id IS NOT NULL;

DROP INDEX IF EXISTS unx_item_library_movie_tmdb;
DROP INDEX IF EXISTS unx_item_library_series_tmdb;
DROP INDEX IF EXISTS idx_media_source_origin_path;
ALTER TABLE media_source DROP COLUMN origin_size;
ALTER TABLE media_source DROP COLUMN origin_mtime_ns;
ALTER TABLE media_source DROP COLUMN origin_path;
