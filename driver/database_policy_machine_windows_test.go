package main

import (
	"testing"

	"golang.org/x/sys/windows"
)

func TestMachineDatabasePolicyWindowsDACL(t *testing.T) {
	for _, tc := range []struct {
		name, sddl string
		parentOnly bool
		want       bool
	}{
		{"admin file", "O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)", false, true},
		{"system owner", "O:SYD:P(A;;FA;;;SY)(A;;FR;;;BU)", false, true},
		{"ordinary owner", "O:BUD:P(A;;FA;;;BA)(A;;FR;;;BU)", false, false},
		{"null DACL", "O:BAD:NO_ACCESS_CONTROL", false, false},
		{"user can write", "O:BAD:P(A;;FA;;;BA)(A;;0x2;;;BU)", false, false},
		{"parent permits unrelated child creation", "O:BAD:P(A;;FA;;;BA)(A;;0x4;;;BU)", true, true},
		{"Dataflect rejects child creation", "O:BAD:P(A;;FA;;;BA)(A;;0x4;;;BU)", false, false},
		{"parent grants delete child", "O:BAD:P(A;;FA;;;BA)(A;;0x40;;;BU)", true, false},
		{"inherit-only ACE", "O:BAD:P(A;;FA;;;BA)(A;OICIIO;0x40;;;CO)", true, true},
		{"deny ACE cannot grant write", "O:BAD:P(D;;0x2;;;BU)(A;;FA;;;BA)(A;;FR;;;BU)", false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			descriptor, err := windows.SecurityDescriptorFromString(tc.sddl)
			if err != nil {
				t.Fatal(err)
			}
			if got := trustedMachinePolicyWindowsDescriptor(descriptor, tc.parentOnly); got != tc.want {
				t.Fatalf("trust result = %v, want %v", got, tc.want)
			}
		})
	}
}
