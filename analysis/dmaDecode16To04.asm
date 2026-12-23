0x800009220: pushfq   
0x800009221: cmp      rcx, 0
0x800009225: je       0x800009518
0x80000922b: mov      qword ptr [rcx + 0x20], r8
0x80000922f: mov      qword ptr [rcx + 0x48], r9
0x800009233: mov      qword ptr [rcx + 0x18], rbx
0x800009237: mov      qword ptr [rcx + 0x28], rdx
0x80000923b: mov      qword ptr [rcx + 0x38], rsi
0x80000923f: mov      qword ptr [rcx + 0x30], rdi
0x800009243: mov      qword ptr [rcx + 0x40], rbp
0x800009247: mov      rdi, qword ptr [rcx + 8]
0x80000924b: mov      rsi, qword ptr [rcx]
0x80000924e: mov      r8, rcx
0x800009251: cmp      rdi, 0
0x800009255: je       0x8000094fc
0x80000925b: cmp      rsi, 0
0x80000925f: jne      0x800009279
0x800009261: mov      rcx, 0x10
0x800009268: xor      rax, rax
0x80000926b: mov      qword ptr [rdi], rax
0x80000926e: add      rdi, 8
0x800009272: loop     0x80000926b
0x800009274: jmp      0x8000094fc
0x800009279: mov      r9, 8
0x800009280: popfq    
0x800009281: pushfq   
0x800009282: mov      byte ptr [rdi], 0
0x800009285: mov      byte ptr [rdi + 4], 0
0x800009289: mov      byte ptr [rdi + 8], 0
0x80000928d: mov      byte ptr [rdi + 0xc], 0
0x800009291: mov      ebp, dword ptr [rsi]
0x800009293: shr      ebp, 1
0x800009295: rcl      al, 1
0x800009297: shr      ebp, 1
0x800009299: rcl      ah, 1
0x80000929b: shr      ebp, 6
0x80000929e: shr      ebp, 1
0x8000092a0: rcl      al, 1
0x8000092a2: shr      ebp, 1
0x8000092a4: rcl      ah, 1
0x8000092a6: shr      ebp, 6
0x8000092a9: shr      ebp, 1
0x8000092ab: rcl      al, 1
0x8000092ad: shr      ebp, 1
0x8000092af: rcl      ah, 1
0x8000092b1: shr      ebp, 6
0x8000092b4: shr      ebp, 1
0x8000092b6: rcl      al, 1
0x8000092b8: shr      ebp, 1
0x8000092ba: rcl      ah, 1
0x8000092bc: shr      ebp, 6
0x8000092bf: mov      ebp, dword ptr [rsi + 4]
0x8000092c2: shr      ebp, 1
0x8000092c4: rcl      al, 1
0x8000092c6: shr      ebp, 1
0x8000092c8: rcl      ah, 1
0x8000092ca: shr      ebp, 6
0x8000092cd: shr      ebp, 1
0x8000092cf: rcl      al, 1
0x8000092d1: shr      ebp, 1
0x8000092d3: rcl      ah, 1
0x8000092d5: shr      ebp, 6
0x8000092d8: shr      ebp, 1
0x8000092da: rcl      al, 1
0x8000092dc: shr      ebp, 1
0x8000092de: rcl      ah, 1
0x8000092e0: shr      ebp, 6
0x8000092e3: shr      ebp, 1
0x8000092e5: rcl      al, 1
0x8000092e7: shr      ebp, 1
0x8000092e9: rcl      ah, 1
0x8000092eb: shr      ebp, 6
0x8000092ee: mov      byte ptr [rdi + 3], al
0x8000092f1: mov      byte ptr [rdi + 0xb], ah
0x8000092f4: mov      ebp, dword ptr [rsi + 8]
0x8000092f7: shr      ebp, 1
0x8000092f9: rcl      al, 1
0x8000092fb: shr      ebp, 1
0x8000092fd: rcl      ah, 1
0x8000092ff: shr      ebp, 6
0x800009302: shr      ebp, 1
0x800009304: rcl      al, 1
0x800009306: shr      ebp, 1
0x800009308: rcl      ah, 1
0x80000930a: shr      ebp, 6
0x80000930d: shr      ebp, 1
0x80000930f: rcl      al, 1
0x800009311: shr      ebp, 1
0x800009313: rcl      ah, 1
0x800009315: shr      ebp, 6
0x800009318: shr      ebp, 1
0x80000931a: rcl      al, 1
0x80000931c: shr      ebp, 1
0x80000931e: rcl      ah, 1
0x800009320: shr      ebp, 6
0x800009323: mov      ebp, dword ptr [rsi + 0xc]
0x800009326: shr      ebp, 1
0x800009328: rcl      al, 1
0x80000932a: shr      ebp, 1
0x80000932c: rcl      ah, 1
0x80000932e: shr      ebp, 6
0x800009331: shr      ebp, 1
0x800009333: rcl      al, 1
0x800009335: shr      ebp, 1
0x800009337: rcl      ah, 1
0x800009339: shr      ebp, 6
0x80000933c: shr      ebp, 1
0x80000933e: rcl      al, 1
0x800009340: shr      ebp, 1
0x800009342: rcl      ah, 1
0x800009344: shr      ebp, 6
0x800009347: shr      ebp, 1
0x800009349: rcl      al, 1
0x80000934b: shr      ebp, 1
0x80000934d: rcl      ah, 1
0x80000934f: shr      ebp, 6
0x800009352: mov      byte ptr [rdi + 2], al
0x800009355: mov      byte ptr [rdi + 0xa], ah
0x800009358: mov      ebp, dword ptr [rsi + 0x10]
0x80000935b: shr      ebp, 1
0x80000935d: rcl      al, 1
0x80000935f: shr      ebp, 1
0x800009361: rcl      ah, 1
0x800009363: shr      ebp, 6
0x800009366: shr      ebp, 1
0x800009368: rcl      al, 1
0x80000936a: shr      ebp, 1
0x80000936c: rcl      ah, 1
0x80000936e: shr      ebp, 6
0x800009371: shr      ebp, 1
0x800009373: rcl      al, 1
0x800009375: shr      ebp, 1
0x800009377: rcl      ah, 1
0x800009379: shr      ebp, 6
0x80000937c: shr      ebp, 1
0x80000937e: rcl      al, 1
0x800009380: shr      ebp, 1
0x800009382: rcl      ah, 1
0x800009384: shr      ebp, 6
0x800009387: mov      ebp, dword ptr [rsi + 0x14]
0x80000938a: shr      ebp, 1
0x80000938c: rcl      al, 1
0x80000938e: shr      ebp, 1
0x800009390: rcl      ah, 1
0x800009392: shr      ebp, 6
0x800009395: shr      ebp, 1
0x800009397: rcl      al, 1
0x800009399: shr      ebp, 1
0x80000939b: rcl      ah, 1
0x80000939d: shr      ebp, 6
0x8000093a0: shr      ebp, 1
0x8000093a2: rcl      al, 1
0x8000093a4: shr      ebp, 1
0x8000093a6: rcl      ah, 1
0x8000093a8: shr      ebp, 6
0x8000093ab: shr      ebp, 1
0x8000093ad: rcl      al, 1
0x8000093af: shr      ebp, 1
0x8000093b1: rcl      ah, 1
0x8000093b3: shr      ebp, 6
0x8000093b6: mov      byte ptr [rdi + 1], al
0x8000093b9: mov      byte ptr [rdi + 9], ah
0x8000093bc: add      rsi, 0x20
0x8000093c0: mov      ebp, dword ptr [rsi]
0x8000093c2: shr      ebp, 1
0x8000093c4: rcl      al, 1
0x8000093c6: shr      ebp, 1
0x8000093c8: rcl      ah, 1
0x8000093ca: shr      ebp, 6
0x8000093cd: shr      ebp, 1
0x8000093cf: rcl      al, 1
0x8000093d1: shr      ebp, 1
0x8000093d3: rcl      ah, 1
0x8000093d5: shr      ebp, 6
0x8000093d8: shr      ebp, 1
0x8000093da: rcl      al, 1
0x8000093dc: shr      ebp, 1
0x8000093de: rcl      ah, 1
0x8000093e0: shr      ebp, 6
0x8000093e3: shr      ebp, 1
0x8000093e5: rcl      al, 1
0x8000093e7: shr      ebp, 1
0x8000093e9: rcl      ah, 1
0x8000093eb: shr      ebp, 6
0x8000093ee: mov      ebp, dword ptr [rsi + 4]
0x8000093f1: shr      ebp, 1
0x8000093f3: rcl      al, 1
0x8000093f5: shr      ebp, 1
0x8000093f7: rcl      ah, 1
0x8000093f9: shr      ebp, 6
0x8000093fc: shr      ebp, 1
0x8000093fe: rcl      al, 1
0x800009400: shr      ebp, 1
0x800009402: rcl      ah, 1
0x800009404: shr      ebp, 6
0x800009407: shr      ebp, 1
0x800009409: rcl      al, 1
0x80000940b: shr      ebp, 1
0x80000940d: rcl      ah, 1
0x80000940f: shr      ebp, 6
0x800009412: shr      ebp, 1
0x800009414: rcl      al, 1
0x800009416: shr      ebp, 1
0x800009418: rcl      ah, 1
0x80000941a: shr      ebp, 6
0x80000941d: mov      byte ptr [rdi + 7], al
0x800009420: mov      byte ptr [rdi + 0xf], ah
0x800009423: mov      ebp, dword ptr [rsi + 8]
0x800009426: shr      ebp, 1
0x800009428: rcl      al, 1
0x80000942a: shr      ebp, 1
0x80000942c: rcl      ah, 1
0x80000942e: shr      ebp, 6
0x800009431: shr      ebp, 1
0x800009433: rcl      al, 1
0x800009435: shr      ebp, 1
0x800009437: rcl      ah, 1
0x800009439: shr      ebp, 6
0x80000943c: shr      ebp, 1
0x80000943e: rcl      al, 1
0x800009440: shr      ebp, 1
0x800009442: rcl      ah, 1
0x800009444: shr      ebp, 6
0x800009447: shr      ebp, 1
0x800009449: rcl      al, 1
0x80000944b: shr      ebp, 1
0x80000944d: rcl      ah, 1
0x80000944f: shr      ebp, 6
0x800009452: mov      ebp, dword ptr [rsi + 0xc]
0x800009455: shr      ebp, 1
0x800009457: rcl      al, 1
0x800009459: shr      ebp, 1
0x80000945b: rcl      ah, 1
0x80000945d: shr      ebp, 6
0x800009460: shr      ebp, 1
0x800009462: rcl      al, 1
0x800009464: shr      ebp, 1
0x800009466: rcl      ah, 1
0x800009468: shr      ebp, 6
0x80000946b: shr      ebp, 1
0x80000946d: rcl      al, 1
0x80000946f: shr      ebp, 1
0x800009471: rcl      ah, 1
0x800009473: shr      ebp, 6
0x800009476: shr      ebp, 1
0x800009478: rcl      al, 1
0x80000947a: shr      ebp, 1
0x80000947c: rcl      ah, 1
0x80000947e: shr      ebp, 6
0x800009481: mov      byte ptr [rdi + 6], al
0x800009484: mov      byte ptr [rdi + 0xe], ah
0x800009487: mov      ebp, dword ptr [rsi + 0x10]
0x80000948a: shr      ebp, 1
0x80000948c: rcl      al, 1
0x80000948e: shr      ebp, 1
0x800009490: rcl      ah, 1
0x800009492: shr      ebp, 6
0x800009495: shr      ebp, 1
0x800009497: rcl      al, 1
0x800009499: shr      ebp, 1
0x80000949b: rcl      ah, 1
0x80000949d: shr      ebp, 6
0x8000094a0: shr      ebp, 1
0x8000094a2: rcl      al, 1
0x8000094a4: shr      ebp, 1
0x8000094a6: rcl      ah, 1
0x8000094a8: shr      ebp, 6
0x8000094ab: shr      ebp, 1
0x8000094ad: rcl      al, 1
0x8000094af: shr      ebp, 1
0x8000094b1: rcl      ah, 1
0x8000094b3: shr      ebp, 6
0x8000094b6: mov      ebp, dword ptr [rsi + 0x14]
0x8000094b9: shr      ebp, 1
0x8000094bb: rcl      al, 1
0x8000094bd: shr      ebp, 1
0x8000094bf: rcl      ah, 1
0x8000094c1: shr      ebp, 6
0x8000094c4: shr      ebp, 1
0x8000094c6: rcl      al, 1
0x8000094c8: shr      ebp, 1
0x8000094ca: rcl      ah, 1
0x8000094cc: shr      ebp, 6
0x8000094cf: shr      ebp, 1
0x8000094d1: rcl      al, 1
0x8000094d3: shr      ebp, 1
0x8000094d5: rcl      ah, 1
0x8000094d7: shr      ebp, 6
0x8000094da: shr      ebp, 1
0x8000094dc: rcl      al, 1
0x8000094de: shr      ebp, 1
0x8000094e0: rcl      ah, 1
0x8000094e2: shr      ebp, 6
0x8000094e5: mov      byte ptr [rdi + 5], al
0x8000094e8: mov      byte ptr [rdi + 0xd], ah
0x8000094eb: add      rsi, 0x20
0x8000094ef: add      rdi, 0x10
0x8000094f3: dec      r9
0x8000094f6: jne      0x800009280
0x8000094fc: mov      rbx, qword ptr [r8 + 0x18]
0x800009500: mov      rdx, qword ptr [r8 + 0x28]
0x800009504: mov      rsi, qword ptr [r8 + 0x38]
0x800009508: mov      rdi, qword ptr [r8 + 0x30]
0x80000950c: mov      rbp, qword ptr [r8 + 0x40]
0x800009510: mov      r9, qword ptr [r8 + 0x48]
0x800009514: mov      r8, qword ptr [r8 + 0x20]
0x800009518: popfq    
0x800009519: mov      eax, 0x20
0x80000951e: ret      
0x80000951f: nop      
