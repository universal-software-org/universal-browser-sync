# Optional hardening

Choices that trade convenience for less stored data. None is implemented; they are meant to be offered as "extra secure" options when setting up a server.

- **Hash the login on the client.** The client would send a hash of the email or username, so the server never stores it readable. Trade-offs: the admin commands can no longer list accounts by name, and email addresses are easy to guess, so the hash only protects against casual exposure.
- **Forget invite usage.** Once an invite code is used, drop `invites.used_by` and `used_at`, so the database no longer records which account joined with which code. Trade-off: you can no longer see who used which invite.
- **Expire idle devices.** Remove devices not seen for a set time (for example 180 days), including their rows and tokens. Trade-off: a browser left unused for that long has to sign in again.

# If someone locks logins out

Anyone who knows a login can keep it at its failure cap (`UBS_LOGIN_FAILURES_PER_MIN`) and stop its owner signing in with the passphrase or recovery key. Devices already signed in keep syncing, and pairing doesn't use the passphrase, so the owner is only stuck with no signed-in device left. Not worth the protocol surface until it happens; watch `ubs_guesses_throttled_total{kind="login"}`.

- **Known-browser tickets.** After a sign-in (signup, login, recovery, pairing) the server returns a `login_ticket`: HMAC with `UBS_SERVER_SECRET` over the login and a random ID, so it stores nothing. Clients keep it per server and login, past sign-out, and send it with logins and recoveries. A valid ticket's attempts count under `login:{login}:{ticket id}`, its own budget at the same cap, so the shared `login:{login}` bucket an attacker fills no longer blocks that browser, and a stolen ticket buys one more budget, nothing else. The guessing cap stays as strict for everyone else.
- **Tell the owner.** When the shared bucket fills, push a notice to the account's devices that sign-ins from new browsers are paused because someone may be guessing.
- Not a higher or per-address cap: the passphrase rule has no word list, so a padded common password can pass, and more guesses per minute would reach it.
