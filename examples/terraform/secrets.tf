# The key Claude sends as x-api-key. It is the only thing between the
# internet and the calendar and mailbox, so it is long, random, and made here
# rather than by a person.
#
# Generated at apply and written straight to the parameter. Ephemeral, and the
# attribute it goes into is write-only, so the key is in neither the plan nor
# the state: the only place to read it is Parameter Store.
#
# Letters and digits only, so it can be pasted into a header without quoting.
# At 64 characters that is still about 380 bits.
ephemeral "aws_secretsmanager_random_password" "api_key" {
  password_length     = 64
  exclude_punctuation = true
}

resource "aws_ssm_parameter" "api_key" {
  name        = "${var.parameter_prefix}/api-key"
  description = "The key a client must send to the ${var.name} function as x-api-key."
  type        = "SecureString"

  value_wo = ephemeral.aws_secretsmanager_random_password.api_key.random_password

  # A write-only value has nothing in state to compare against, so this number
  # is what tells Terraform to write a new one.
  value_wo_version = var.api_key_version
}

# apple-id, app-password and mail-address have no resource here on purpose.
# A person makes the app-specific password at account.apple.com and puts the
# parameters in place by hand — README.md has the commands — so that none of
# them ever passes through Terraform. The function's role is allowed to read
# them by name in iam.tf.
