package contributors

import "github.com/cuenv/cuenv/schema"

// A secret in Infisical Cloud EU project `waddle-ci`, environment `prod`. The
// project holds CI secrets only; GitHub Actions reads it as the
// `github-actions` machine identity (Viewer), logging in with the job's OIDC
// token (contributors c.#Infisical + c.#InfisicalOidc), so GitHub stores no
// Infisical credential.
#InfisicalSecret: schema.#InfisicalSecret & {
	// TODO: UUID of Infisical project `waddle-ci` (Project Settings).
	projectId:   ""
	environment: "prod"
	apiUrl:      "https://eu.infisical.com"
}
