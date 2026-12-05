// crd-cost-check validates CustomResourceDefinition manifests with the same
// apiextensions-apiserver validation the Kubernetes API server runs on create
// and update, including the CEL rule cost estimation. A CRD whose
// x-kubernetes-validations exceed the cost budget is rejected by the API
// server (and therefore by a Flux server-side dry-run), so this fails first.
package main

import (
	"context"
	"fmt"
	"os"

	apiextensions "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions"
	apiextensionsv1 "k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/v1"
	"k8s.io/apiextensions-apiserver/pkg/apis/apiextensions/validation"
	"k8s.io/apimachinery/pkg/runtime"
	"k8s.io/apimachinery/pkg/util/yaml"
)

func main() {
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: crd-cost-check <crd.yaml>...")
		os.Exit(2)
	}
	failed := false
	for _, path := range os.Args[1:] {
		if err := check(path); err != nil {
			fmt.Fprintf(os.Stderr, "FAIL %s\n%v\n", path, err)
			failed = true
			continue
		}
		fmt.Printf("ok   %s\n", path)
	}
	if failed {
		os.Exit(1)
	}
}

func check(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	dec := yaml.NewYAMLOrJSONDecoder(f, 4096)
	for {
		var v1crd apiextensionsv1.CustomResourceDefinition
		if err := dec.Decode(&v1crd); err != nil {
			if err.Error() == "EOF" {
				return nil
			}
			return err
		}
		if v1crd.Kind != "CustomResourceDefinition" {
			continue
		}
		scheme := runtime.NewScheme()
		_ = apiextensionsv1.AddToScheme(scheme)
		scheme.Default(&v1crd)
		var crd apiextensions.CustomResourceDefinition
		if err := apiextensionsv1.Convert_v1_CustomResourceDefinition_To_apiextensions_CustomResourceDefinition(&v1crd, &crd, nil); err != nil {
			return err
		}
		errs := validation.ValidateCustomResourceDefinition(context.Background(), &crd)
		if len(errs) > 0 {
			return errs.ToAggregate()
		}
	}
}
