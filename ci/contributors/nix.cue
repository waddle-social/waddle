package contributors

import "github.com/cuenv/cuenv/schema"

// #Nix mirrors cuenv's Nix contributor while pinning the GitHub Action to the
// immutable revision behind v3.22.3. Keep the script fallback aligned with the
// upstream contributor when upgrading cuenv.
#Nix: schema.#Contributor & {
	id: "nix"
	tasks: [{
		id:       "nix.install"
		label:    "Install Determinate Nix"
		priority: 2
		script:   "curl --proto '=https' --tlsv1.2 -sSf -L https://install.determinate.systems/nix | sh -s -- install linux --no-confirm --init none"
		ci: github: permissions: "id-token": "write"
		provider: github: {
			uses: "DeterminateSystems/determinate-nix-action@021c8a1bd3570eb21f5c20a054812b0c4d9ca614"
			with: "extra-conf": "accept-flake-config = true"
		}
	}]
}

// #Hestia mirrors cuenv 0.55's Hestia contributor without enabling its
// repository-wide generated workflow. Waddle owns that workflow separately so
// its privileged Nix installer can also be pinned to an immutable revision.
#Hestia: schema.#Contributor & {
	id: "hestia"
	tasks: [{
		id:       "hestia.setup"
		label:    "Setup Hestia Nix Cache"
		priority: 4
		dependsOn: ["nix.install"]
		provider: github: {
			uses: "Mic92/hestia@fb239a2f72d4b6e26eec5425f289dea23b27a527"
			with: {
				version:                 "v2.0.0"
				"upstream-cache-filter": "true"
				"drain-timeout":         "900"
			}
		}
	}]
}

// #Cachix replaces #Hestia in Cachix-backed projects so Cachix owns Nix's
// scalar post-build-hook without conflict. It reads from waddle-social (also
// declared in flake.nix nixConfig) and pushes only on pushes to main, omitting
// authToken completely on non-main runs so workflows outside main never write
// credentials to disk. pushFilter skips throwaway source and staging store paths.
#Cachix: schema.#Contributor & {
	id: "cachix"
	tasks: [{
		id:       "cachix.setup"
		label:    "Setup Cachix"
		priority: 5
		dependsOn: ["nix.install"]
		provider: github: {
			uses: "cachix/cachix-action@38b082610b782e7e93e209c35fd730d399dee866"
			with: {
				name:       "waddle-social"
				authToken:  "${{ (github.event_name == 'push' && github.ref == 'refs/heads/main') && secrets.CACHIX_AUTH_TOKEN || '' }}"
				skipPush:   "${{ github.event_name != 'push' || github.ref != 'refs/heads/main' }}"
				pushFilter: "(-source$|-dummy-src$|-vendor-staging$|waddle-member-|waddle-ci-sandbox-probe)"
			}
		}
	}]
}
