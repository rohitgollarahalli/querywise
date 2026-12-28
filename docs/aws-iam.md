# AWS RDS and Aurora IAM authentication

Some teams do not allow long-lived database passwords. With IAM database authentication the "password" is a token that QueryWise signs locally from your AWS credentials. It is valid for 15 minutes, and RDS checks it only when a connection is opened: a session that is already open is not cut when the token expires.

This is PostgreSQL only for now (RDS for PostgreSQL and Aurora PostgreSQL). It is off by default and lives behind a cargo feature, so the normal binary is unchanged:

```
cargo install --path . --features aws-iam
```

A build without the feature refuses a URL that asks for IAM, instead of connecting without it.

## Connect

Put the user, host and region in the URL and set `aws_iam=true`. There is no password:

```
querywise "postgres://app_user@mydb.abc123.eu-west-1.rds.amazonaws.com:5432/app?aws_iam=true&aws_region=eu-west-1"
```

- `aws_region` is the region of the database. If you leave it out, `AWS_REGION` or `AWS_DEFAULT_REGION` is used. With neither, QueryWise stops with an error.
- The port defaults to 5432.
- A password in the URL is refused: the token replaces it.
- `aws_iam` and `aws_region` are removed before the URL goes to the database driver.

## TLS is required

RDS refuses IAM authentication without TLS, so QueryWise adds `sslmode=require` when the URL has no `sslmode`, and refuses `disable`, `allow` and `prefer`. `verify-ca` and `verify-full` are accepted and are the better choice: download the [RDS certificate bundle](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.SSL.html) and add `&sslmode=verify-full&sslrootcert=/path/to/global-bundle.pem`. Plain `require` encrypts the connection but does not check who answers.

## Credentials

QueryWise reads static credentials only, in this order:

1. `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and, if you have one, `AWS_SESSION_TOKEN`.
2. The profile named by `AWS_PROFILE` (default `default`) in `~/.aws/credentials`, or the file named by `AWS_SHARED_CREDENTIALS_FILE`.

SSO, `assume-role` profiles, `credential_process` and instance or container metadata are not read. If you use one of those, export its short-lived keys first, for example with `aws configure export-credentials --format env`, and run QueryWise in that shell. The keys are read again each time the token is renewed.

## Policy and database user

The IAM identity needs permission to connect as the database user:

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": "rds-db:connect",
      "Resource": "arn:aws:rds-db:eu-west-1:123456789012:dbuser:db-ABCDEFGHIJKL0123456789/app_user"
    }
  ]
}
```

`db-ABCDEFGHIJKL...` is the instance's resource id (`DbiResourceId`; for Aurora, the cluster resource id), not its name. On the database side, enable IAM for the user (and keep it read-only, see [the read-only role guide](read-only-role.md)):

```sql
CREATE USER app_user WITH LOGIN;
GRANT rds_iam TO app_user;
```

## How the token works

The token is an AWS Signature Version 4 presigned `GET` request for the `rds-db` service with `Action=connect` and `DBUser=<user>`, valid for 900 seconds. QueryWise builds it itself (HMAC-SHA256, no extra dependency, no AWS SDK, no call to AWS) and sends it as the password. A fresh token replaces the old one in the connection pool every 10 minutes, so connections opened later in a long session still authenticate. If a renewal fails (the credentials are gone or expired), QueryWise retries every 30 seconds and keeps using the last token; new connections then fail with an authentication error until the credentials work again.

The token and your secret key are never printed, logged, or put in an audit line or an MCP error reply. The status bar shows the URL without any token.

## Not covered

- MySQL and MariaDB (`AWSAuthenticationPlugin`).
- RDS Proxy and cross-account roles were not tried.
- This was verified with unit tests, including AWS's published Signature V4 test vectors. It has not been run against a live RDS instance. If you try it on one, please say so in issue #139.
