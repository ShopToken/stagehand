# Overview

`stagehand` is a command to manage local dev environments. It pairs particularly well with nix flake setups. All configuration is stored under `~/.stagehand/stagehand.db` as a sqlite database. There are two main concepts in stagehand, services and deployments.

## Services

Represent the apps or services that you are developing locally and would like to test. Services have a name, a local git root, commands for starting & stopping the service, as well as a port to be exposed while the service is running. Services should be started inside of a branch associated with a worktree so that multiple copies can run at once.

stagehand differentiates between a dependency command and a service command. Dependencies represent things that all versions of the service need but can be shared (like postgres). Both sets of commands should be safe to re-run.

In order to configure a service, it should make sure to both bind its runtime to the env variable BASE_SERVICE_IP and look for other associated services with BASE_SERVICE_IP. This will require that each service on your system binds to a different port. To differentiate between deployments you can use the environment variable `DEPLOYMENT_NAME` as a prefix/suffix for things like database names.

A service's commands don't run with the environment stagehand was started in. They get `BASE_SERVICE_IP`, `DEPLOYMENT_NAME`, and the variables that describe your session (`HOME`, `USER`, `TERM`, locale, `SSH_AUTH_SOCK`, nix and proxy settings), with a `PATH` that leaves out `/nix/store` entries. Anything else, such as a `PGPORT` from the direnv or `nix develop` shell stagehand happens to be started in, is dropped, so one repository's settings can't reach another's service. A service has to set up what it needs itself, for example by starting its commands with `nix develop --command`.

## Deployments

A Deployment represents a group of services, configured to branches, all operating on the same BASE_SERVICE_IP. It allows you to run multiple end to end tests with different configurations of dependent services.

You can configure deployment service branches with:
`stagehand deployment set default --branch foo-service=new_branch_name` Which would set the foo-service to use new_branch_name on the default deployment

Once all branches are configured, use `stagehand deployment up default` to start a default local deployment

To start or stop only some of a deployment's services, name them: `stagehand deployment up default foo-service` or `stagehand deployment down default foo-service bar-service`. The deployment counts as up once every service is running and as down once none is; in between its status shows as `degraded` or `partial`.

To see the current state of a deployment run `stagehand deployment get <deployment_name>`

Once running, a deployment is set up behind a reverse proxy and domain names are registered locally so you can visit services at urls like:
`http://<service_name>.<deployment_name>.ltv.internal:8000` 
The default prefix is configurable through the config command


## Usage

`stagehand setup` once per reboot (requires sudo password)

`stagehand help` show commands and their usage 
`stagehand help <command>` show sub commands of <command> and their usage 

`stagehand tui` WIP - a tui to manage all configuration


## Other
If you generally use nix, which is highly recommended, include stagehand as a flake dependency in all services. Then inside of a shell hook have the service register itself with stagehand so that it is immediately available for deployments 

Each service's output is written to `~/.stagehand/deployments/<deployment_name>/<service_name>.log`, which is the first place to look when a service fails to start.
