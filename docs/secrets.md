# Stored logins and the key that protects them (DAF Phase 18)

## What is kept, and who can read it

A login is stored once, encrypted with a key of its own, which is encrypted with the master key
(`CREDENTIAL_MASTER_KEY`, only in `.env`). The database alone shows nothing. One worker gets a login, for one
run in progress of its own adapter, and each hand-out is in the audit log. The AI never sees a value.
`secret://<courier or task>/login` names a login wherever one has to be named.

```
courier login <courier or task>            # store it, typed hidden (an organization's admin)
courier logins                             # what is stored: whose, by whom, last used, refused, expiring
courier login-remove <courier or task>     # take it back
```

A login that is replaced or taken back is **erased** in the same moment; who stored and used it stays in the
audit log. The update to this phase also erased those replaced before. Database backups made earlier still
hold them, encrypted.

## Changing the master key

Do it when somebody who should not know `.env` may have seen it, or once a year. Nobody types a login again.

1. `make rotate-master-key` makes a new key and keeps the old one beside it in `.env`.
2. Back up `.env`, then `make up`. The Engine reads with both keys and moves everything when it starts.
3. `make rotate-master-key-finish` asks the Engine whether anything still needs the old key and, if not,
   takes it out of `.env`. Run `make up` once more.

Keep the old key with any database backup from before: that backup can be read with it only. Whoever has both
the old key and an old backup can still read the logins in it; when that is the worry, change the passwords
at the sites too.

`courier-engine admin check-secrets` counts what is stored, what still needs the old key and what cannot be
read, without showing anything.

## When a login cannot be read

That happens when `.env` got another key by hand. The Engine opens everything once when it starts and every
hour. What it cannot open counts as not stored: a run of a task that needs it is refused at once
(`login_unreadable`), a courier asks for the login, and a platform admin gets one alert a day
(`needs_person`, reason `secrets_unreadable`). `admin check-secrets` names what it is. Put the right key back
and restart: what was stored with it works again. Logins stored in between need the key of that time and
must be stored again, and a webhook call that came due meanwhile was dropped. Without the right key, store
the logins again.
