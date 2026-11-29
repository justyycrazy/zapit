# 阶段 1 fixture HTTP 服务：127.0.0.1 静态文件服务（零外部依赖）
# 用法: powershell -ExecutionPolicy Bypass -File serve_fixture.ps1 -Port 18123 -Root test-output
param(
    [int]$Port = 18123,
    [string]$Root = "test-output"
)

$listener = New-Object System.Net.HttpListener
$listener.Prefixes.Add("http://127.0.0.1:$Port/")
$listener.Start()
$rootPath = (Resolve-Path $Root).Path
Write-Output "serving $rootPath on http://127.0.0.1:$Port/"

$mime = @{
    ".m3u8" = "application/vnd.apple.mpegurl"
    ".ts"   = "video/mp2t"
}

try {
    while ($listener.IsListening) {
        $ctx = $listener.GetContext()
        try {
            $rel = [Uri]::UnescapeDataString($ctx.Request.Url.AbsolutePath).TrimStart("/")
            $file = Join-Path $rootPath ($rel -replace "/", "\")
            if ((Test-Path $file -PathType Leaf) -and ((Resolve-Path $file).Path.StartsWith($rootPath))) {
                $ext = [IO.Path]::GetExtension($file).ToLower()
                $ct = if ($mime.ContainsKey($ext)) { $mime[$ext] } else { "application/octet-stream" }
                $bytes = [IO.File]::ReadAllBytes($file)
                $ctx.Response.ContentType = $ct
                $ctx.Response.ContentLength64 = $bytes.Length
                $ctx.Response.OutputStream.Write($bytes, 0, $bytes.Length)
            }
            else {
                $ctx.Response.StatusCode = 404
            }
        }
        catch {
            try { $ctx.Response.StatusCode = 500 } catch {}
        }
        finally {
            try { $ctx.Response.OutputStream.Close() } catch {}
        }
    }
}
finally {
    $listener.Stop()
}
