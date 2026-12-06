ALTER TABLE "automation_media" ADD COLUMN "etag" TEXT NOT NULL DEFAULT '';
-- #[toasty::breakpoint]
CREATE INDEX "index_automation_media_name_etag" ON "automation_media" ("name", "etag");
