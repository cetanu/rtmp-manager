CREATE TABLE "webhook_audit" (
    "id" INTEGER NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "method" TEXT NOT NULL,
    "platform" TEXT NOT NULL,
    "outcome" TEXT NOT NULL,
    "status_code" INTEGER NOT NULL,
    "detail" TEXT,
    "content_type" TEXT,
    "headers_json" TEXT NOT NULL,
    "payload" TEXT NOT NULL,
    "body_bytes" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
