# Set up an agent the way INSTALL.md describes, connect to it, remove it.
# For disposable machines (CI), elevated.
param(
    [Parameter(Mandatory)][string]$Program,
    [Parameter(Mandatory)][string]$Msi
)
$ErrorActionPreference = 'Stop'
$Program = (Resolve-Path $Program).Path
function Invoke-Checked([string]$Exe) {
    & $Exe @args
    if ($LASTEXITCODE -ne 0) { throw "$Exe $args failed: $LASTEXITCODE" }
}
function Invoke-Msi([string]$Action) {
    $log = Join-Path $env:TEMP 'flanager-msi.log'
    $p = Start-Process msiexec -ArgumentList "$Action `"$Msi`" /qn /norestart /l*v `"$log`"" -Wait -PassThru
    # 3010: done, but a file that was in use goes away with the next restart.
    if ($p.ExitCode -notin 0, 3010) { Get-Content $log; throw "msiexec $Action failed: $($p.ExitCode)" }
    $script:pending = $p.ExitCode -eq 3010
}
$pki = Join-Path ([IO.Path]::GetTempPath()) "flanager-smoke-$([guid]::NewGuid())"
Invoke-Checked $Program keygen init --out $pki
Invoke-Checked $Program keygen node --ca $pki --name smoke --out "$pki\smoke"
Invoke-Checked $Program keygen node --ca $pki --name viewer --out "$pki\viewer" --client

$dir = 'C:\ProgramData\flanager'
$agent = 'C:\Program Files\flanager\flanager-agent.exe'
Invoke-Msi '/i'
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item "$pki\ca.crt", "$pki\smoke\node.crt", "$pki\smoke\node.key" $dir
@'
[agent]
host_id = "smoke"
allow_updates = true

[tls]
ca_cert = "ca.crt"
server_cert = "node.crt"
server_key = "node.key"
'@ | Set-Content -Encoding ascii "$dir\agent.toml"
Invoke-Checked $agent agent install
Invoke-Checked $agent probe --host smoke --endpoint 127.0.0.1:9420 --count 2 `
    --ca "$pki\ca.crt" --cert "$pki\viewer\client.crt" --key "$pki\viewer\client.key"
Invoke-Msi '/x'
if (Get-Service flanager-agent -ErrorAction SilentlyContinue) { throw 'the service is still registered' }
if ((Test-Path $agent) -and -not $pending) { throw "$agent is still there" }
