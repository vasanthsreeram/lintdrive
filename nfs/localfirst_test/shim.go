package cmd

import "path"

// clean is defined in lintdrive_nfs_fs.go, which needs JuiceFS; the same
// function for testing local-first mode on its own.
func clean(p string) string {
	if p == "" {
		return "/"
	}
	return path.Clean("/" + p)
}
