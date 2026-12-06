CREATE TABLE "notification_deliveries" (
    "id" INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
    "rule_name" TEXT NOT NULL,
    "trigger" TEXT NOT NULL,
    "test" BOOLEAN NOT NULL,
    "finished_at_ms" INTEGER NOT NULL,
    "error" TEXT
);
