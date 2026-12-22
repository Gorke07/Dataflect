/*
 * A PAM module for the driver's live SSH tests only: it asks one keyboard-interactive question, "One-time code: ",
 * with echo off, and accepts exactly the code given as its `code=` argument. A fixed code keeps the tests
 * deterministic where a real TOTP module would need the clock; the question still reaches the client as a server
 * question that is not "Password:", which is what stage 2 of docs/design/2026-12-21-ssh-parola-2fa.md answers.
 */
#include <security/pam_appl.h>
#include <security/pam_modules.h>
#include <stdlib.h>
#include <string.h>

PAM_EXTERN int pam_sm_authenticate(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    const char *code = NULL;
    for (int i = 0; i < argc; i++) {
        if (strncmp(argv[i], "code=", 5) == 0) {
            code = argv[i] + 5;
        }
    }
    if (code == NULL || *code == '\0') {
        return PAM_AUTH_ERR;
    }
    const struct pam_conv *conv = NULL;
    if (pam_get_item(pamh, PAM_CONV, (const void **)&conv) != PAM_SUCCESS || conv == NULL || conv->conv == NULL) {
        return PAM_AUTH_ERR;
    }
    struct pam_message message = {PAM_PROMPT_ECHO_OFF, "One-time code: "};
    const struct pam_message *messages[1] = {&message};
    struct pam_response *responses = NULL;
    if (conv->conv(1, messages, &responses, conv->appdata_ptr) != PAM_SUCCESS || responses == NULL) {
        return PAM_AUTH_ERR;
    }
    int accepted = responses[0].resp != NULL && strcmp(responses[0].resp, code) == 0;
    if (responses[0].resp != NULL) {
        free(responses[0].resp);
    }
    free(responses);
    return accepted ? PAM_SUCCESS : PAM_AUTH_ERR;
}

PAM_EXTERN int pam_sm_setcred(pam_handle_t *pamh, int flags, int argc, const char **argv) {
    return PAM_SUCCESS;
}
