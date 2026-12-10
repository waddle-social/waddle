package cuenv

#PlaceholderDigest: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
#Digest:            =~"^sha256:[a-f0-9]{64}$" & !=#PlaceholderDigest
#GitSha:            =~"^[a-f0-9]{40}$"

#LinkBoardDigest:     #Digest @tag(linkBoardDigest)
#AiChatbotDigest:     #Digest @tag(aiChatbotDigest)
#DecisionPollsDigest: #Digest @tag(decisionPollsDigest)
#GithubDigest:        #Digest @tag(githubDigest)
#JevJudgmentsDigest:  #Digest @tag(jevJudgmentsDigest)
#ServerImageDigest:   #Digest @tag(serverImageDigest)

#GitHubActionsRoom: "github-actions@muc.waddle.social"

#PublishedExtensionModules: [
	{
		name:      "link-board"
		registry:  "ghcr.io/waddle-social/waddle/extensions/link-board"
		digest:    #LinkBoardDigest
		namespace: "urn:waddle:link-board:1"
		config: {}
		capabilityGrants: [
			"message.enrich",
			"launch",
			"pubsub.publish",
			"ui.declarative",
		]
	},
	{
		name:      "ai-chatbot"
		registry:  "ghcr.io/waddle-social/waddle/extensions/ai-chatbot"
		digest:    #AiChatbotDigest
		namespace: "urn:waddle:ai-chatbot:1"
		config: {
			provider:   "openrouter"
			deployment: "default"
			model:      "openrouter/free"
		}
		capabilityGrants: [
			"message.enrich",
			"host.mam.read",
			"host.members.read",
			"host.channels.read",
			"host.spaces.read",
			"host.message.send",
			"commands",
		]
	},
	{
		name:      "decision-polls"
		registry:  "ghcr.io/waddle-social/waddle/extensions/decision-polls"
		digest:    #DecisionPollsDigest
		namespace: "urn:waddle:decision-polls:1"
		config: {}
		capabilityGrants: [
			"message.enrich",
			"commands",
			"launch",
			"pubsub.publish",
			"host.message.send",
			"ui.declarative",
		]
	},
	{
		name:      "github"
		registry:  "ghcr.io/waddle-social/waddle/extensions/github"
		digest:    #GithubDigest
		namespace: "urn:waddle:web-integration:1"
		config: admins: ["rawkode@waddle.social"]
		providerRoomGrants: [#GitHubActionsRoom]
		capabilityGrants: [
			"message.enrich",
			"host.message.send",
			"commands",
			"pubsub.publish",
		]
	},
	{
		name:      "jev-judgments"
		registry:  "ghcr.io/waddle-social/waddle/extensions/jev-judgments"
		digest:    #JevJudgmentsDigest
		namespace: "urn:waddle:safety-scores:1"
		config: {
			provider:        "openrouter"
			deployment:      "default"
			model:           "typesafe/jev-1.13"
			credential_name: "default"
		}
		capabilityGrants: ["message.observe", "room.result.publish"]
		roomObservation: {
			generation: 3
			scope: {
				kind:  "rooms"
				rooms: []
			}
			max_concurrent: 8
		}
		runtimeLimits: {
			invocation_timeout_ms:   10000
			http_timeout_ms:         4000
			http_max_response_bytes: 65536
			http_max_requests:       1
		}
	},
]

#CheckedInGitOpsValues: {
	extensions: {
		enabled: false
		modules: []
		...
	}
	extraSecretRefs: ["waddle-runtime-secrets", "waddle-livekit-config"]
	secret: {
		runtimeSecretName: "waddle-runtime-secrets"
		...
	}
	...
}

#PublishedValues: {
	cutoverGuard: {
		enabled: true
		allowedRevisions: [...#GitSha]
	}
	image: {
		digest: #ServerImageDigest
		...
	}
	extensions: {
		enabled: true
		modules: #PublishedExtensionModules
		...
	}
	// Published with every release so the restricted runtime's handoff
	// names the same Git SHA as the pod's WADDLE_GIT_SHA.
	restrictedRuntime: {
		releaseGitSha: #GitSha
		...
	}
	...
}

#ExternalSecretNoDefaultPassword: {
	kind: "ExternalSecret"
	spec: {
		data: [...{
			remoteRef: {
				property: !="password"
				...
			}
			...
		}]
		...
	}
	...
}
