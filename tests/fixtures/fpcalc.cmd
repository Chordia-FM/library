@echo off
rem Stands in for Chromaprint's fpcalc: the same fingerprint for every file but a broken one. For the
rem song called "Known" it complains about the end of the file and leaves with 3, as Debian's does.
echo %2 | findstr broken >nul && (echo ERROR: Could not open the input file 1>&2 & exit /b 2)
echo {"duration": 215.05, "fingerprint": "AQABz0mUSEkSRRcOLA"}
echo %2 | findstr Known >nul && (echo ERROR: Error decoding audio frame (End of file^) 1>&2 & exit /b 3)
exit /b 0
