/* GetHostNameW: Windows 8 and later; NT 5.2 only has the ANSI form. */
#include <winsock2.h>
#include <windows.h>

int WINAPI GetHostNameW(PWSTR name, int namelen)
{
    char ansi[256];
    int i;
    if (!name || namelen <= 0) { WSASetLastError(WSAEFAULT); return SOCKET_ERROR; }
    if (gethostname(ansi, sizeof(ansi)) != 0) return SOCKET_ERROR;
    if ((int)lstrlenA(ansi) >= namelen) { WSASetLastError(WSAEFAULT); return SOCKET_ERROR; }
    for (i = 0; ansi[i]; i++) name[i] = (WCHAR)(unsigned char)ansi[i];
    name[i] = 0;
    return 0;
}
