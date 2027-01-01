$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Test-NoNewer([string]$Installed, [string]$Target) {
    $pattern = '\A(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-(alpha|beta|rc)\.(0|[1-9][0-9]*))?\z'
    $a = [regex]::Match($Installed, $pattern)
    $b = [regex]::Match($Target, $pattern)
    if (!$a.Success -or !$b.Success) { return $false }
    for ($i = 1; $i -le 3; $i++) {
        $order = Compare-Number $a.Groups[$i].Value $b.Groups[$i].Value
        if ($order -ne 0) { return $order -lt 0 }
    }
    $stages = @{ alpha = 0; beta = 1; rc = 2; '' = 3 }
    $left = $stages[$a.Groups[4].Value]
    $right = $stages[$b.Groups[4].Value]
    if ($left -ne $right) { return $left -lt $right }
    if ($left -eq 3) { return $true }
    return (Compare-Number $a.Groups[5].Value $b.Groups[5].Value) -le 0
}

function Compare-Number([string]$A, [string]$B) {
    if ($A.Length -ne $B.Length) { return [Math]::Sign($A.Length - $B.Length) }
    return [string]::CompareOrdinal($A, $B)
}

function Get-ExecutableVersion([string]$Executable) {
    try {
        $lines = @(& $Executable --version 2>$null)
        if ($LASTEXITCODE -eq 0 -and $lines.Count -eq 1 -and $lines[0] -cmatch '^amesh (.+)$') {
            return $Matches[1]
        }
    } catch {
        # An executable we cannot identify gets the same protection as a development build.
    }
    return $null
}

function Confirm-Version([string]$Installed, [string]$Target) {
    if (Test-NoNewer $Installed $Target) { return }
    if ([Console]::IsInputRedirected -or ![Environment]::UserInteractive) {
        throw "Existing amesh version '$Installed' preserved; target is '$Target'."
    }
    try { $answer = Read-Host "Existing amesh version '$Installed', target '$Target'. Replace it? [y/N]" }
    catch { throw "Existing amesh version '$Installed' preserved; no confirmation." }
    if ($answer -cnotmatch '^[yY]$') { throw "Existing amesh version '$Installed' preserved." }
}

function Assert-PlainPath([string]$Path) {
    while ($Path) {
        try {
            $item = Get-Item -LiteralPath $Path -Force
            if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
                throw "Cannot verify hub or installation identity through a reparse path: $Path"
            }
        } catch [System.Management.Automation.ItemNotFoundException] {
            # Missing destination or its parent is normal on a first installation.
        }
        $Path = [IO.Path]::GetDirectoryName($Path)
    }
}

function Resolve-StateFile([string]$State) {
    # Match the hub's state_sidecar: follow the state file's own links, not its ancestors.
    for ($i = 0; $i -lt 40; $i++) {
        try { $item = Get-Item -LiteralPath $State -Force }
        catch [System.Management.Automation.ItemNotFoundException] { break }
        if (!($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            $item.LinkType -notin @('SymbolicLink', 'Junction')) { break }
        $targets = @($item.Target)
        if ($targets.Count -ne 1 -or !$targets[0]) { throw "Cannot resolve hub state link: $State" }
        $State = [IO.Path]::Combine([IO.Path]::GetDirectoryName($State), [string]$targets[0])
    }
    return $State
}

function Get-Profile {
    $bind = $env:AMESH_BIND
    if ($null -eq $bind) { $bind = '127.0.0.1:8378' }
    $parsed = [regex]::Match($bind, '\A(?:\[(?<host>[^\]]+)\]|(?<host>[^:]+)):(?<port>[0-9]+)\z')
    $address = $null
    $port = 0
    if (!$parsed.Success -or
        ![Net.IPAddress]::TryParse($parsed.Groups['host'].Value, [ref]$address) -or
        ![int]::TryParse($parsed.Groups['port'].Value, [ref]$port) -or
        $port -lt 1 -or $port -gt 65535) {
        throw "Cannot verify hub environment: invalid AMESH_BIND '$bind'."
    }
    $probe = $address
    if ($address.Equals([Net.IPAddress]::Any)) { $probe = [Net.IPAddress]::Loopback }
    elseif ($address.Equals([Net.IPAddress]::IPv6Any)) { $probe = [Net.IPAddress]::IPv6Loopback }
    $canRestart = [Net.IPAddress]::IsLoopback($address) -or
                  $address.Equals([Net.IPAddress]::Any) -or $address.Equals([Net.IPAddress]::IPv6Any)
    $covering = @($address)
    if ($canRestart -or @(Get-NetIPAddress | Where-Object {
            [Net.IPAddress]::Parse($_.IPAddress).Equals($address)
        }).Count -gt 0) {
        $covering += @($probe, [Net.IPAddress]::IPv6Any)
        if ($probe.AddressFamily -eq [Net.Sockets.AddressFamily]::InterNetwork) {
            $covering += [Net.IPAddress]::Any
        }
    }
    $state = $env:AMESH_STATE
    if (!$state) {
        $homePath = $env:USERPROFILE
        if (!$homePath) { $homePath = [Environment]::GetFolderPath('UserProfile') }
        $state = Join-Path $homePath '.amesh\state.db'
    } elseif (![IO.Path]::IsPathRooted($state)) {
        $state = Join-Path (Get-Location).ProviderPath $state
    }
    $state = [IO.Path]::GetFullPath($state)
    if ([IO.Path]::GetExtension($state) -ceq '.json') { $state = [IO.Path]::ChangeExtension($state, '.db') }
    $state = Resolve-StateFile $state
    return [pscustomobject]@{
        Address = $address; Covering = $covering; Port = $port; Marker = "$state.pid"
        CanRestart = $canRestart
        Url = [UriBuilder]::new('http', $probe.ToString(), $port).Uri.AbsoluteUri.TrimEnd('/')
        Auth = $env:AMESH_TOKEN
    }
}

function Get-LocalReply($Profile, [string]$Route, [string]$Token, [bool]$ReadBody = $false) {
    $request = [Net.WebRequest]::Create($Profile.Url + $Route)
    $request.Proxy = $null
    $request.Timeout = 3000
    $request.ReadWriteTimeout = 3000
    if ($Token) { $request.Headers['Authorization'] = "Bearer $Token" }
    try { $response = $request.GetResponse() }
    catch [Net.WebException] {
        $response = $_.Exception.Response
        if (!$response) { throw }
    }
    try {
        $body = $null
        if ($ReadBody) {
            $reader = [IO.StreamReader]::new($response.GetResponseStream())
            try { $body = $reader.ReadToEnd() | ConvertFrom-Json }
            finally { $reader.Dispose() }
        }
        return [pscustomobject]@{ Status = [int]$response.StatusCode; Body = $body }
    } finally { $response.Dispose() }
}

function Get-MarkerProcess([string]$Marker) {
    if (![IO.File]::Exists($Marker)) { return $null }
    $token = Get-Content -LiteralPath $Marker -TotalCount 1
    $parsed = [regex]::Match([string]$token, '\A([1-9][0-9]*)(?::([0-9]+))?\z')
    $id = 0
    if (!$parsed.Success -or ![int]::TryParse($parsed.Groups[1].Value, [ref]$id)) {
        throw "Cannot verify hub marker: $Marker"
    }
    try { $process = [Diagnostics.Process]::GetProcessById($id) }
    catch [ArgumentException] { return $null }
    try {
        # Keep the actual process handle open through identity checks and termination.
        $null = $process.Handle
        if ($process.HasExited) { $process.Dispose(); return $null }
        $started = $process.StartTime.ToFileTimeUtc()
        if ($parsed.Groups[2].Success -and
            $parsed.Groups[2].Value -cne $started.ToString([Globalization.CultureInfo]::InvariantCulture)) {
            $process.Dispose()
            return $null
        }
        return [pscustomobject]@{
            Process = $process; Token = $token; Complete = $parsed.Groups[2].Success
        }
    } catch { $process.Dispose(); throw }
}

function Get-Hub($Profile, [string]$Executable) {
    # A covering listener blocks a cold swap; a restart still needs the exact bind address.
    $listeners = @(Get-NetTCPConnection -State Listen | Where-Object {
        $_.LocalPort -eq $Profile.Port -and ($Profile.Covering -contains [Net.IPAddress]::Parse($_.LocalAddress))
    })
    $candidate = Get-MarkerProcess $Profile.Marker
    if (!$listeners.Count -and !$candidate) { return $null }
    try {
        $identityError = "Cannot verify hub identity at $($Profile.Url) from $($Profile.Marker). Stop the correct hub and rerun."
        if ($listeners.Count -ne 1 -or !$candidate -or !$candidate.Complete -or
            $listeners[0].OwningProcess -ne $candidate.Process.Id -or
            ![Net.IPAddress]::Parse($listeners[0].LocalAddress).Equals($Profile.Address) -or
            ![IO.File]::Exists($Executable)) {
            throw $identityError
        }
        try {
            if (!('AmeshInstallFile' -as [type])) {
                Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

public static class AmeshInstallFile {
    [StructLayout(LayoutKind.Sequential)]
    private struct FileId {
        public ulong Volume, Low, High;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetFileInformationByHandleEx(
        SafeFileHandle file, int infoClass, out FileId info, uint size);

    private static FileId ReadId(FileStream file) {
        FileId id;
        if (!GetFileInformationByHandleEx(file.SafeFileHandle, 18, out id, 24))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return id;
    }

    public static bool Same(string left, string right) {
        using (var a = File.Open(left, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete))
        using (var b = File.Open(right, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete)) {
            FileId x = ReadId(a), y = ReadId(b);
            return (x.Low != 0 || x.High != 0) &&
                x.Volume == y.Volume && x.Low == y.Low && x.High == y.High;
        }
    }
}
'@
            }
            $same = [AmeshInstallFile]::Same($candidate.Process.MainModule.FileName, $Executable)
        }
        catch { throw "$identityError $($_.Exception.Message)" }
        if (!$same) { throw $identityError }
        $health = Get-LocalReply $Profile '/health' '' $true
        if ($health.Status -ne 200 -or $health.Body.ok -ne $true -or
            $health.Body.name -cne 'amesh' -or !$health.Body.build) {
            throw "Cannot verify hub health at $($Profile.Url)."
        }
        $anonymous = Get-LocalReply $Profile '/snapshot' ''
        if ($Profile.Auth) {
            if ($anonymous.Status -ne 401 -or (Get-LocalReply $Profile '/snapshot' $Profile.Auth).Status -ne 200) {
                throw "Cannot verify hub auth environment; check AMESH_TOKEN."
            }
        } elseif ($anonymous.Status -ne 200) {
            throw "Cannot verify hub auth environment; check AMESH_TOKEN."
        }
        return [pscustomobject]@{
            Process = $candidate.Process; Token = $candidate.Token
            Build = [string]$health.Body.build; Version = [string]$health.Body.version
        }
    } catch {
        if ($candidate) { $candidate.Process.Dispose() }
        throw
    }
}

function Move-InstallFile([string]$From, [string]$To) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        try { [IO.File]::Move($From, $To); return }
        catch {
            $reason = $_.Exception
            while ($reason.InnerException) { $reason = $reason.InnerException }
            if (($reason -isnot [IO.IOException] -and $reason -isnot [UnauthorizedAccessException]) -or
                $watch.ElapsedMilliseconds -ge 2000) {
                throw "Cannot move '$From' to '$To'. Please close the program using it and rerun: $($reason.Message)"
            }
            Start-Sleep -Milliseconds 150
        }
    }
}

function Start-VerifiedHub($Old, $Profile, [string]$Executable, [string]$Target, [bool]$Restoring = $false) {
    & $Executable serve --background
    $startExit = $LASTEXITCODE
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $detail = 'no healthy listener'
    while ($watch.ElapsedMilliseconds -lt 15000) {
        $new = $null
        try {
            $new = Get-Hub $Profile $Executable
            if ($new) {
                $sameBuild = $new.Build -ceq $Old.Build
                if ($new.Token -cne $Old.Token -and $sameBuild -eq $Restoring -and $new.Version -ceq $Target) {
                    return
                }
                $detail = "listener token $($new.Token), build $($new.Build), version $($new.Version)"
            }
        } catch { $detail = $_.Exception.Message }
        finally { if ($new) { $new.Process.Dispose() } }
        Start-Sleep -Milliseconds 250
    }
    throw "New hub not verified at $($Profile.Url) (serve exit $startExit): $detail"
}

function Restart-Hub($Old, $Profile, [string]$Executable, [string]$Target) {
    if (!$Old.Process.HasExited) {
        try { $Old.Process.Kill() }
        catch [InvalidOperationException] {
            if (!$Old.Process.HasExited) { throw }
        }
        if (!$Old.Process.WaitForExit(10000)) { throw "The old hub did not exit (token $($Old.Token))." }
    }
    Start-VerifiedHub $Old $Profile $Executable $Target
}

function Test-PathEntry([string]$Value, [string]$Directory) {
    foreach ($part in $Value.Split(';')) {
        $expanded = [Environment]::ExpandEnvironmentVariables($part.Trim().Trim('"'))
        if (!$expanded -or ![IO.Path]::IsPathRooted($expanded)) { continue }
        try {
            if ([string]::Equals([IO.Path]::GetFullPath($expanded).TrimEnd('\','/'),
                                 $Directory.TrimEnd('\','/'), [StringComparison]::OrdinalIgnoreCase)) {
                return $true
            }
        } catch [ArgumentException] { }
    }
    return $false
}

function Add-PathEntry([string]$Value, [string]$Directory) {
    if (!$Value) { return $Directory }
    return "$Value;$Directory"
}

function Update-UserPath([string]$Directory) {
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
    try {
        $raw = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if (!(Test-PathEntry $raw $Directory)) {
            $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            if ($key.GetValueNames() -contains 'Path') { $kind = $key.GetValueKind('Path') }
            if ($kind -notin @([Microsoft.Win32.RegistryValueKind]::String, [Microsoft.Win32.RegistryValueKind]::ExpandString)) {
                throw 'User Path is not a string; cannot update it safely.'
            }
            $key.SetValue('Path', (Add-PathEntry $raw $Directory), $kind)
            # A no-op deletion broadcasts the user environment change without rewriting Path.
            [Environment]::SetEnvironmentVariable(('AMESH_INSTALL_NOTIFY_' + [guid]::NewGuid().ToString('N')),
                                                  [NullString]::Value, 'User')
        }
    } finally { $key.Dispose() }
    if (!(Test-PathEntry $env:Path $Directory)) { $env:Path = Add-PathEntry $env:Path $Directory }
}

function Install-Amesh {
    if ($env:OS -ne 'Windows_NT' -or !$env:LOCALAPPDATA) { throw 'The Windows installer requires LOCALAPPDATA.' }
    $tag = '@AMESH_RELEASE_TAG@'
    $target = $tag.Substring(1)
    if (!$tag.StartsWith('v') -or !(Test-NoNewer $target $target)) { throw 'Use install.ps1 from a GitHub release.' }
    $release = "https://github.com/tlhc/amesh/releases/download/$tag"
    $directory = [IO.Path]::GetFullPath((Join-Path $env:LOCALAPPDATA 'Programs\amesh'))
    if ([Environment]::ExpandEnvironmentVariables($directory) -cne $directory) {
        throw "The user Path cannot hold '$directory': environment variable expansion changes the directory. Use the release zip and configure your own Path."
    }
    if ($directory.Contains(';')) {
        throw "The user Path cannot hold '$directory': semicolon separates Path entries. Use the release zip and configure your own Path."
    }
    $executable = Join-Path $directory 'amesh.exe'
    $receipt = Join-Path $directory '.amesh-release-install'
    $receiptText = 'amesh release installer v1'
    Assert-PlainPath $executable
    Assert-PlainPath $receipt
    $existing = [IO.File]::Exists($executable)
    $owned = [IO.File]::Exists($receipt) -and ([IO.File]::ReadAllText($receipt).Trim() -ceq $receiptText)
    if (($existing -or [IO.File]::Exists($receipt)) -and !$owned) {
        throw "Existing installation at '$executable' has no recognized receipt; it was preserved."
    }
    if ($existing) { Confirm-Version (Get-ExecutableVersion $executable) $target }
    foreach ($command in @(Get-Command amesh.exe -All -CommandType Application -ErrorAction SilentlyContinue)) {
        if (![string]::Equals($command.Source, $executable, [StringComparison]::OrdinalIgnoreCase)) {
            Write-Warning "Another amesh on PATH may shadow this installation: $($command.Source). It will not be migrated."
        }
    }
    $profile = if ($existing) { Get-Profile } else { $null }
    $null = [IO.Directory]::CreateDirectory($directory)
    $stage = Join-Path $directory ('.amesh-stage-' + [guid]::NewGuid().ToString('N'))
    $null = [IO.Directory]::CreateDirectory($stage)
    $backup = $null
    $oldHub = $null
    $placed = $false
    $receiptCreated = $false
    try {
        $asset = "amesh-$tag-windows-x86_64.zip"
        $checksums = Join-Path $stage 'SHA256SUMS'
        $zip = Join-Path $stage $asset
        Write-Host "Downloading amesh $target."
        Invoke-WebRequest -UseBasicParsing -Uri "$release/SHA256SUMS" -OutFile $checksums -TimeoutSec 120
        Invoke-WebRequest -UseBasicParsing -Uri "$release/$asset" -OutFile $zip -TimeoutSec 120
        $lines = @(Get-Content -LiteralPath $checksums | Where-Object { $_.EndsWith("  $asset", [StringComparison]::Ordinal) })
        $checksumPattern = '\A[a-fA-F0-9]{64}  ' + [regex]::Escape($asset) + '\z'
        if ($lines.Count -ne 1 -or $lines[0] -cnotmatch $checksumPattern) {
            throw "Missing or duplicate checksum for $asset."
        }
        if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ine $lines[0].Substring(0,64)) {
            throw "Invalid checksum for $asset."
        }
        Expand-Archive -LiteralPath $zip -DestinationPath $stage
        $staged = Join-Path $stage "amesh-$tag-windows-x86_64\amesh.exe"
        if ((Get-ExecutableVersion $staged) -cne $target) { throw "Downloaded executable did not report version $target." }
        if ($existing) {
            $oldHub = Get-Hub $profile $executable
            if ($oldHub -and !$profile.CanRestart) {
                throw "Cannot automatically restart a hub bound to $($profile.Url). Stop it manually and rerun."
            }
            $backup = Join-Path $directory ('.amesh-backup-' + [guid]::NewGuid().ToString('N') + '.exe')
            Move-InstallFile $executable $backup
            try { Move-InstallFile $staged $executable }
            catch {
                if (![IO.File]::Exists($executable)) { Move-InstallFile $backup $executable }
                throw
            }
        } else {
            try {
                if (!$owned) {
                    $file = [IO.File]::Open($receipt, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
                    $receiptCreated = $true
                    try {
                        $bytes = [Text.Encoding]::ASCII.GetBytes("$receiptText`n")
                        $file.Write($bytes, 0, $bytes.Length)
                    } finally { $file.Dispose() }
                }
                Move-InstallFile $staged $executable
            } catch {
                if ($receiptCreated -and ![IO.File]::Exists($executable)) { [IO.File]::Delete($receipt) }
                throw
            }
        }
        $placed = $true
        if ($oldHub) {
            Write-Warning "Restarting the hub with this terminal's environment; an in-flight request may have an unknown outcome."
            Restart-Hub $oldHub $profile $executable $target
        }
        if ($existing) {
            & $executable setup --from $executable
            if ($LASTEXITCODE -ne 0) { throw "Updating existing amesh integrations failed (exit $LASTEXITCODE)." }
        }
        Update-UserPath $directory
        foreach ($file in Get-ChildItem -LiteralPath $directory -Filter '.amesh-backup-*.exe' -File) {
            if ($file.Name -cmatch '^\.amesh-backup-[0-9a-f]{32}\.exe$') {
                try { [IO.File]::Delete($file.FullName) }
                catch { Write-Warning "An open session still holds '$($file.FullName)'; it will be cleaned on a later install." }
            }
        }
        Write-Host "Installed amesh $target at $executable"
        if (!$existing) { Write-Host 'Next step: amesh setup' }
        else { Write-Host 'Open agent sessions keep their old clients until reopened (OpenCode: opencode reload).' }
        Write-Host 'Reopen your terminal if its PATH has not updated.'
    } catch {
        $failure = $_
        if (!$placed -and $oldHub -and $oldHub.Process.HasExited -and
            [IO.File]::Exists($executable) -and (!$backup -or ![IO.File]::Exists($backup))) {
            try { Start-VerifiedHub $oldHub $profile $executable $oldHub.Version $true }
            catch { Write-Warning "The old executable was retained but its hub could not be restored: $_" }
        }
        if ($placed) {
            Write-Warning "The new executable is at '$executable'. It may already have opened the state; it was not rolled back."
        }
        if ($backup -and [IO.File]::Exists($backup)) { Write-Warning "Previous executable retained at '$backup'." }
        throw $failure
    } finally {
        if ($oldHub) { $oldHub.Process.Dispose() }
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-Amesh
