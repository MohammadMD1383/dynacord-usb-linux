0x8000812e0: mov      qword ptr [rsp + 8], rcx
0x8000812e5: sub      rsp, 0x28
0x8000812e9: cmp      qword ptr [rsp + 0x30], 0
0x8000812ef: jne      0x8000812f8
0x8000812f1: xor      eax, eax
0x8000812f3: jmp      0x8000813b9
0x8000812f8: mov      rax, qword ptr [rsp + 0x30]
0x8000812fd: cmp      qword ptr [rax + 8], 0
0x800081302: je       0x80008130f
0x800081304: mov      rax, qword ptr [rsp + 0x30]
0x800081309: cmp      qword ptr [rax], 0
0x80008130d: jne      0x80008131e
0x80008130f: mov      rax, qword ptr [rsp + 0x30]
0x800081314: imul     rax, qword ptr [rax + 0x10], 3
0x800081319: jmp      0x8000813b9
0x80008131e: mov      rax, qword ptr [rsp + 0x30]
0x800081323: mov      rax, qword ptr [rax + 8]
0x800081327: mov      qword ptr [rsp + 0x18], rax
0x80008132c: mov      rax, qword ptr [rsp + 0x30]
0x800081331: mov      rax, qword ptr [rax]
0x800081334: mov      qword ptr [rsp + 8], rax
0x800081339: mov      qword ptr [rsp + 0x10], 0
0x800081342: jmp      0x800081351
0x800081344: mov      rax, qword ptr [rsp + 0x10]
0x800081349: inc      rax
0x80008134c: mov      qword ptr [rsp + 0x10], rax
0x800081351: mov      rax, qword ptr [rsp + 0x30]
0x800081356: mov      rax, qword ptr [rax + 0x10]
0x80008135a: cmp      qword ptr [rsp + 0x10], rax
0x80008135f: jae      0x8000813af
0x800081361: mov      rax, qword ptr [rsp + 0x18]
0x800081366: mov      eax, dword ptr [rax]
0x800081368: sar      eax, 8
0x80008136b: mov      dword ptr [rsp], eax
0x80008136e: mov      rax, qword ptr [rsp + 0x18]
0x800081373: add      rax, 4
0x800081377: mov      qword ptr [rsp + 0x18], rax
0x80008137c: mov      rax, qword ptr [rsp + 8]
0x800081381: movzx    ecx, word ptr [rsp]
0x800081385: mov      word ptr [rax], cx
0x800081388: mov      eax, dword ptr [rsp]
0x80008138b: sar      eax, 0x10
0x80008138e: mov      ecx, 1
0x800081393: imul     rcx, rcx, 2
0x800081397: mov      rdx, qword ptr [rsp + 8]
0x80008139c: mov      byte ptr [rdx + rcx], al
0x80008139f: mov      rax, qword ptr [rsp + 8]
0x8000813a4: add      rax, 3
0x8000813a8: mov      qword ptr [rsp + 8], rax
0x8000813ad: jmp      0x800081344
0x8000813af: mov      rax, qword ptr [rsp + 0x30]
0x8000813b4: imul     rax, qword ptr [rax + 0x10], 3
0x8000813b9: add      rsp, 0x28
0x8000813bd: ret      
