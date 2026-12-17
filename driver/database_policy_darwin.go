//go:build darwin && cgo

package main

/*
#include <errno.h>
#include <sys/acl.h>

static int trusted_machine_policy_acl(int fd) {
	acl_t acl = acl_get_fd_np(fd, ACL_TYPE_EXTENDED);
	if (!acl) {
		return errno == ENOENT;
	}
	int entry_id = ACL_FIRST_ENTRY;
	int trusted = 0;
	for (;;) {
		acl_entry_t entry;
		if (acl_get_entry(acl, entry_id, &entry) != 0) {
			trusted = (errno == EINVAL);
			break;
		}
		acl_tag_t tag;
		if (!entry || acl_get_tag_type(entry, &tag) != 0 || tag != ACL_EXTENDED_DENY) {
			break;
		}
		entry_id = ACL_NEXT_ENTRY;
	}
	acl_free(acl);
	return trusted;
}
*/
import "C"

func trustedMachinePolicyUnixACL(fd int) bool {
	return C.trusted_machine_policy_acl(C.int(fd)) != 0
}
