# Security Policy

## Reporting a vulnerability

Report vulnerabilities privately through [Security Advisories](https://github.com/zhs852/thufur/security/advisories/new). Don't open a public issue or discussion for them. Include the Thufur version or commit, the host's system version and hardware, the guest and the component affected, steps or a program that reproduces the problem, and the impact you expect. You will receive an acknowledgement and updates until a fix is released. Please keep the details private until then.

## Scope

Reports about Thufur's own code are in scope, especially anything that lets a guest affect the host beyond what its configuration allows: the VMM and its devices, the app and its library, the `thufur` command and its MCP server, and Thufur Tools with the guest drivers. For a vulnerability in a third-party component Thufur ships, such as libtpms, OpenSSL, EDK2 or SeaBIOS, report it to that project, and tell the maintainer if a Thufur release carries the affected version.

## Supported versions

Fixes go to the latest version.
