param(
    [Parameter(Mandatory = $true)]
    [string] $Store
)

$ErrorActionPreference = 'Stop'

if (-not (Test-Path -LiteralPath $Store)) {
    exit 0
}

$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$system = [System.Security.Principal.SecurityIdentifier]::new('S-1-5-18')
$admins = [System.Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
$allowed = @($sid.Value, $system.Value, $admins.Value)

# The repository record and Cargo homes are private to the current user. Trees,
# environments, and the store skeleton allow SYSTEM and Administrators too.
function Test-PrivatePath {
    param([string] $Path)

    $relative = $Path.Substring($Store.Length).TrimStart('\')
    $parts = $relative.Split('\')
    if ($parts[0] -eq 'cargo') {
        return $true
    }
    if ($parts[0] -ne 'repos') {
        return $false
    }
    # The record directory and its record require an owner-only DACL. The
    # editor link and any legacy Cargo home below it use the store policy.
    return $parts.Count -eq 2 -or ($parts.Count -eq 3 -and $parts[2] -eq 'record.json')
}

function Set-StoreObjectAcl {
    param(
        [string] $Path,
        [bool] $IsDirectory
    )

    if ($IsDirectory) {
        $acl = [System.Security.AccessControl.DirectorySecurity]::new()
        $inherit = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
    }
    else {
        $acl = [System.Security.AccessControl.FileSecurity]::new()
        $inherit = [System.Security.AccessControl.InheritanceFlags]::None
    }

    $acl.SetAccessRuleProtection($true, $false)
    $principals = if (Test-PrivatePath $Path) { @($sid) } else { @($sid, $system, $admins) }
    foreach ($principal in $principals) {
        $rule = [System.Security.AccessControl.FileSystemAccessRule]::new(
            $principal,
            [System.Security.AccessControl.FileSystemRights]::FullControl,
            $inherit,
            [System.Security.AccessControl.PropagationFlags]::None,
            [System.Security.AccessControl.AccessControlType]::Allow
        )
        [void] $acl.AddAccessRule($rule)
    }
    Set-Acl -LiteralPath $Path -AclObject $acl
}

Write-Host "Store root attributes: $((Get-Item -LiteralPath $Store -Force).Attributes)"

$stack = [System.Collections.Generic.Stack[string]]::new()
$stack.Push($Store)
$count = 0
while ($stack.Count -gt 0) {
    $current = $stack.Pop()
    $item = Get-Item -LiteralPath $current -Force
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        Write-Host "Reparse point: $current -> $($item.LinkTarget)"
        $target = $item.LinkTarget
        if ($item.PSIsContainer -and $target) {
            if (-not [System.IO.Path]::IsPathRooted($target)) {
                $target = Join-Path (Split-Path -Parent $current) $target
            }
            if (Test-Path -LiteralPath $target -PathType Container) {
                $resolved = (Resolve-Path -LiteralPath $target).Path
                $prefix = $Store.TrimEnd('\') + '\'
                if ($resolved.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
                    [System.IO.Directory]::Delete($current, $false)
                    New-Item -ItemType Directory -Path $current | Out-Null
                    Get-ChildItem -LiteralPath $resolved -Force |
                        Copy-Item -Destination $current -Recurse -Force
                    Write-Host "Replaced reparse point with a real directory: $current"
                    $stack.Push($current)
                }
            }
        }
        continue
    }
    Set-StoreObjectAcl -Path $current -IsDirectory $item.PSIsContainer
    $count++
    if ($item.PSIsContainer) {
        Get-ChildItem -LiteralPath $current -Force | ForEach-Object {
            $stack.Push($_.FullName)
        }
    }
}
Write-Host "Normalized ACLs on $count tool store objects."

# turbo setup rejects an owner or allow ACE outside the three principals above.
$offenders = 0
$stack.Push($Store)
while ($stack.Count -gt 0) {
    $current = $stack.Pop()
    $item = Get-Item -LiteralPath $current -Force
    if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
        continue
    }
    $acl = Get-Acl -LiteralPath $current
    $expected = if (Test-PrivatePath $current) { @($sid.Value) } else { $allowed }
    $owner = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin $expected) {
        Write-Host "Unsafe owner on $current for $owner"
        $offenders++
    }
    foreach ($ace in $acl.Access) {
        if ($ace.AccessControlType -ne [System.Security.AccessControl.AccessControlType]::Allow) {
            continue
        }
        $aceSid = $ace.IdentityReference.Translate([System.Security.Principal.SecurityIdentifier]).Value
        if ($aceSid -notin $expected) {
            Write-Host "Unsafe ACE on $current for $($ace.IdentityReference) ($aceSid)"
            $offenders++
        }
    }
    if ($item.PSIsContainer) {
        Get-ChildItem -LiteralPath $current -Force | ForEach-Object {
            $stack.Push($_.FullName)
        }
    }
}
if ($offenders -gt 0) {
    throw "Found $offenders unsafe tool store owner or ACL entries."
}
Write-Host 'Verified tool store owners and ACLs.'
