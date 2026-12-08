package contributors

import (
	"github.com/cuenv/cuenv/schema"
	c "github.com/cuenv/cuenv/contrib/contributors"
)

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

// c.#Infisical and c.#InfisicalOidc, moved after dependency setup (Bun
// install, priority 20) so the GitHub OIDC token is minted right before
// `cuenv ci` logs in: the token expires about five minutes after it is issued.
// The setup check must follow the token, because it validates the OIDC env.
#InfisicalOidc: _infisicalLate & {#from: c.#InfisicalOidc, #priority: 25}
#Infisical:     _infisicalLate & {#from: c.#Infisical, #priority: 26}

_infisicalLate: schema.#Contributor & {
	#from:     schema.#Contributor
	#priority: int
	id:        #from.id
	when:      #from.when
	tasks: [for t in #from.tasks {
		{for k, v in t if k != "priority" {(k): v}}
		priority: #priority
	}]
}
