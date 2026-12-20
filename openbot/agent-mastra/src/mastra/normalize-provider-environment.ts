// Mastra constructs some provider clients while its modules load, before our Bot configuration
// runs. Deployment environments use blank values for providers that were not selected; normalize
// those before importing Mastra so its eager clients use their ordinary default endpoints.
for (const key of ["OPENAI_BASE_URL", "ANTHROPIC_BASE_URL"]) {
  if (process.env[key] !== undefined && !process.env[key]?.trim()) {
    delete process.env[key];
  }
}
