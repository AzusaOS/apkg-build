package main

import (
	"os"
	"path/filepath"
	"testing"

	"gopkg.in/yaml.v3"
)

func TestPreserveLibBuildFieldParsesFromYAML(t *testing.T) {
	var instructions buildInstructions
	if err := yaml.Unmarshal([]byte("version: '*'\npreserve_lib: true\nsource: []\n"), &instructions); err != nil {
		t.Fatal(err)
	}
	if !instructions.PreserveLib {
		t.Fatal("preserve_lib: true was not applied to build instructions")
	}
}

func testOrganizeEnv(t *testing.T, preserveLib bool) (*buildEnv, string, string) {
	t.Helper()
	dist := t.TempDir()
	e := &buildEnv{
		backend:  NewLocal(),
		i:        &buildInstructions{PreserveLib: preserveLib},
		category: "dev-lang",
		name:     "rust",
		pvrf:     "1.98.1.linux.amd64",
		dist:     dist,
	}
	coreLib := filepath.Join(dist, e.getDir("core"), "lib")
	if err := os.MkdirAll(coreLib, 0755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(coreLib, "librustc_driver.so"), []byte("compiler library"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(coreLib, "librustc_driver.la"), []byte("host build paths"), 0644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(dist, "pkg", "main"), 0755); err != nil {
		t.Fatal(err)
	}
	return e, coreLib, filepath.Join(dist, e.getDir("libs"), "lib")
}

func TestPreserveLibKeepsCoreLibrariesAndStillRemovesLibtoolArchives(t *testing.T) {
	e, coreLib, libsLib := testOrganizeEnv(t, true)
	if err := e.organize(); err != nil {
		t.Fatal(err)
	}
	if info, err := os.Stat(filepath.Join(coreLib, "librustc_driver.so")); err != nil || !info.Mode().IsRegular() {
		t.Fatalf("runtime library was not retained as a regular core file: info=%v err=%v", info, err)
	}
	if _, err := os.Stat(filepath.Join(coreLib, "librustc_driver.la")); !os.IsNotExist(err) {
		t.Fatalf("libtool archive should still be removed, got err=%v", err)
	}
	if _, err := os.Stat(libsLib); !os.IsNotExist(err) {
		t.Fatalf("preserve_lib unexpectedly created split libs package directory: err=%v", err)
	}
}

func TestDefaultOrganizationStillMovesCoreLibraries(t *testing.T) {
	e, coreLib, libsLib := testOrganizeEnv(t, false)
	if err := e.organize(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(libsLib, "librustc_driver.so")); err != nil {
		t.Fatalf("default organization did not move library into libs package: %v", err)
	}
	if info, err := os.Lstat(coreLib); err != nil || info.Mode()&os.ModeSymlink == 0 {
		t.Fatalf("default organization should leave the standard core-to-libs symlink: info=%v err=%v", info, err)
	}
}
