$ErrorActionPreference = 'Stop'

$packageArgs = @{
    packageName    = $env:ChocolateyPackageName
    fileType       = 'exe'
    url64bit       = 'https://github.com/honix9/wispseek/releases/download/v0.4.1/WispSeek-Setup-0.4.1-x64-Full.exe'
    checksum64     = '16DA939B81E0C1A7E88832B88B0EE7DEE9A4C559907A02DA3D8ED8D7106EDF98'
    checksumType64 = 'sha256'
    silentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-'
    validExitCodes = @(0)
    softwareName   = 'WispSeek*'
}

Install-ChocolateyPackage @packageArgs
