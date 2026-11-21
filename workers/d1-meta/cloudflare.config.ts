import { defineWorkerConfig, bindings } from "cf/config";

// Configure your dedicated D1 database ID before deploying via `cf deploy`.
// Keep META_AUTH_TOKEN in Worker secrets (never in config or git).
export default defineWorkerConfig({
  name: "lintdrive-d1-meta",
  compatibilityDate: "2026-04-01",
  entrypoint: "src/index.ts",
  env: {
    DB: bindings.d1({
      name: "lintdrive-d1-meta-dev",
      id: "00000000-0000-0000-0000-000000000000",
    }),
  },
});
