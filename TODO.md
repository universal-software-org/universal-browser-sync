# Optional hardening

Choices that trade convenience for less stored data. None is implemented; they are meant to be offered as "extra secure" options when setting up a server.

- **Hash the login on the client.** The client would send a hash of the email or username, so the server never stores it readable. Trade-offs: the admin commands can no longer list accounts by name, and email addresses are easy to guess, so the hash only protects against casual exposure.
- **Forget invite usage.** Once an invite code is used, drop `invites.used_by` and `used_at`, so the database no longer records which account joined with which code. Trade-off: you can no longer see who used which invite.
- **Expire idle devices.** Remove devices not seen for a set time (for example 180 days), including their rows and tokens. Trade-off: a browser left unused for that long has to sign in again.
