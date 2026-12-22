# The image of the driver's live SSH password and one-time code tests (`PasswordServer` in tests/common/mod.rs):
# Alpine with OpenSSH built with PAM, socat, the Google Authenticator PAM module, and a fixed-code PAM module built
# here so no compiler stays in the image. Build from this directory:
#   docker build -t dataflect-test-sshd:2 crates/driver/tests/sshd
FROM alpine:3.22.8 AS build
RUN apk add --no-cache build-base linux-pam-dev
COPY pam_dataflect_code.c /src/
RUN cc -shared -fPIC -O2 -Wall -Werror -o /src/pam_dataflect_code.so /src/pam_dataflect_code.c -lpam

FROM alpine:3.22.8
RUN apk add --no-cache openssh-server-pam linux-pam socat google-authenticator
COPY --from=build /src/pam_dataflect_code.so /usr/lib/security/pam_dataflect_code.so
