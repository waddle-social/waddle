package cmd

import (
	"context"
	"fmt"
	"sort"
	"strings"

	"github.com/spf13/cobra"
	"github.com/waddle-social/waddle/infrastructure/waddle.cloud/internal/config"
	"github.com/waddle-social/waddle/infrastructure/waddle.cloud/internal/secrets"
)

// ponytail: one-shot 1Password -> Infisical migration; delete this command and the
// `onepassword` config section once every cluster's bootstrap secrets live in Infisical.
var secretsCmd = &cobra.Command{
	Use:   "secrets",
	Short: "Secret backend operations",
}

var secretsCopyFromOnePasswordCmd = &cobra.Command{
	Use:   "copy-from-1password",
	Short: "Copy bootstrap secrets from 1Password into the configured Infisical store",
	Long: "Copies the 1Password item at --from-path and its /<environment> child into secrets.secretPath " +
		"and secrets.secretPath/<environment> of the configured Infisical project. Prints key names, never values.",
	RunE: runSecretsCopyFromOnePassword,
}

// Retired with 1Password Connect; nothing reads them any more.
const retiredOnePasswordConnectKeyPrefix = "ONEPASSWORD_CONNECT_"

func init() {
	rootCmd.AddCommand(secretsCmd)
	secretsCmd.AddCommand(secretsCopyFromOnePasswordCmd)
	secretsCopyFromOnePasswordCmd.Flags().String("cluster", "", "Cluster name (resolves to clusters/<name>.yaml)")
	secretsCopyFromOnePasswordCmd.Flags().String("file", "", "Path to cluster config file")
	secretsCopyFromOnePasswordCmd.Flags().String("from-path", "", "1Password secret path to copy from, e.g. /projects/waddle-social")
}

func runSecretsCopyFromOnePassword(cmd *cobra.Command, _ []string) error {
	ctx := cmd.Context()
	clusterName, _ := cmd.Flags().GetString("cluster")
	cfgFile, _ := cmd.Flags().GetString("file")
	fromPath, _ := cmd.Flags().GetString("from-path")
	if strings.TrimSpace(fromPath) == "" {
		return fmt.Errorf("--from-path is required")
	}

	// config.Load, not loadConfigForClusterOrFile: runtime secrets are not in Infisical yet.
	resolved, err := resolveConfigPath(clusterName, cfgFile)
	if err != nil {
		return err
	}
	cfg, err := config.Load(resolved)
	if err != nil {
		return err
	}
	if secrets.NormalizeProvider(cfg.Secrets.Provider) != secrets.ProviderInfisical {
		return fmt.Errorf("secrets.provider must be %q to copy into Infisical", secrets.ProviderInfisical)
	}

	src, err := secrets.NewOnePasswordStore(ctx, secrets.OnePasswordConfig{
		Vault:   cfg.OnePassword.Vault,
		Account: cfg.OnePassword.Account,
	})
	if err != nil {
		return fmt.Errorf("create 1password store: %w", err)
	}
	dst, err := getOrCreateSecretStore(ctx, cfg)
	if err != nil {
		return err
	}

	copied, err := copyBootstrapSecrets(ctx, src, dst, fromPath, cfg)
	if err != nil {
		return err
	}
	for _, line := range copied {
		fmt.Fprintln(cmd.OutOrStdout(), line)
	}
	return nil
}

// copyBootstrapSecrets copies fromPath -> secrets.secretPath and
// fromPath/<environment> -> secretPathForCluster(cfg). It returns "path KEY" lines.
func copyBootstrapSecrets(ctx context.Context, src, dst secrets.Store, fromPath string, cfg *config.Config) ([]string, error) {
	fromBase := strings.TrimRight(strings.TrimSpace(fromPath), "/")
	pairs := [][2]string{
		{fromBase, strings.TrimSpace(cfg.Secrets.SecretPath)},
		{fromBase + "/" + strings.TrimSpace(cfg.Environment), secretPathForCluster(cfg)},
	}

	var copied []string
	for _, pair := range pairs {
		from, to := pair[0], pair[1]
		values, err := src.GetSecrets(ctx, from)
		if err != nil {
			return copied, fmt.Errorf("read %s from 1password: %w", from, err)
		}
		if err := dst.EnsurePath(ctx, to); err != nil {
			return copied, fmt.Errorf("ensure %s: %w", to, err)
		}

		keys := make([]string, 0, len(values))
		for key := range values {
			if !strings.HasPrefix(key, retiredOnePasswordConnectKeyPrefix) {
				keys = append(keys, key)
			}
		}
		sort.Strings(keys)
		for _, key := range keys {
			if err := dst.SetSecret(ctx, to, key, values[key]); err != nil {
				return copied, fmt.Errorf("write %s/%s: %w", to, key, err)
			}
			copied = append(copied, to+" "+key)
		}
	}
	return copied, nil
}
