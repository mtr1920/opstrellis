ALTER TABLE "usage_events" ADD COLUMN "received_at" timestamp with time zone;--> statement-breakpoint
CREATE INDEX "usage_user_received_idx" ON "usage_events" USING btree ("user_id","received_at");