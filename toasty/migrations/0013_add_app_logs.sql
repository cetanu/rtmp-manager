CREATE TABLE "app_logs" (
    "id" INTEGER NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "level" TEXT NOT NULL,
    "target" TEXT NOT NULL,
    "message" TEXT NOT NULL,
    PRIMARY KEY ("id")
);
