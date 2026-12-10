#version 450
// vkscene: a GRID x GRID field of cubes. Each instance is one column; its height rides
// a ripple spreading from the centre. Positions come from gl_InstanceIndex, so the
// only vertex data is one unit cube (position + normal).
layout(location = 0) in vec3 in_pos;
layout(location = 1) in vec3 in_nrm;
layout(set = 0, binding = 0) uniform Scene {
    mat4 viewproj;
    vec4 eye;    // xyz: camera position
    vec4 light;  // xyz: direction towards the light
    float time;
    int grid;
} u;
layout(location = 0) out vec3 v_pos;
layout(location = 1) out vec3 v_nrm;
layout(location = 2) out vec3 v_col;

void main() {
    int g = u.grid;
    float x = float(gl_InstanceIndex % g) - float(g - 1) * 0.5;
    float z = float(gl_InstanceIndex / g) - float(g - 1) * 0.5;
    float d = length(vec2(x, z));
    float h = 1.1 + 0.9 * sin(d * 0.55 - u.time * 2.2);
    // Unit cube is [-0.5, 0.5]^3: base on y = 0, top at y = 2h.
    vec3 p = in_pos * vec3(0.82, 2.0 * h, 0.82) + vec3(x, h, z);
    v_pos = p;
    v_nrm = in_nrm;  // axis-aligned scaling keeps face normals
    float a = atan(z, x) / 6.2831853;
    v_col = 0.55 + 0.45 * cos(6.2831853 * (vec3(0.0, 0.33, 0.67) + a + d * 0.03 + u.time * 0.05));
    v_col *= 0.55 + 0.45 * clamp(h / 2.0, 0.0, 1.0);  // taller columns brighter
    gl_Position = u.viewproj * vec4(p, 1.0);
}
