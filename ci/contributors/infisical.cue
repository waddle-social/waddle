package contributors

import "github.com/cuenv/cuenv/schema"

// A secret in Infisical Cloud EU, project `waddle-cloud` (slug
// waddle-cloud-v-jld), environment `prod`. CI reads `prod:/ci/**` as the
// `github-actions` machine identity, logging in with GitHub Actions OIDC
// (contributors c.#Infisical + c.#InfisicalOidc), so GitHub stores no
// Infisical credential.
#InfisicalSecret: schema.#InfisicalSecret & {
	projectId:   "48d021ef-59cc-40bb-b01c-6236bcc8dea6"
	environment: "prod"
	apiUrl:      "https://eu.infisical.com"
}
