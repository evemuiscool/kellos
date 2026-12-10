#version 450
layout(location = 0) in vec3 v_pos;
layout(location = 1) in vec3 v_nrm;
layout(location = 2) in vec3 v_col;
layout(set = 0, binding = 0) uniform Scene {
    mat4 viewproj;
    vec4 eye;
    vec4 light;
    float time;
    int grid;
} u;
layout(location = 0) out vec4 out_col;

const vec3 FOG = vec3(0.015, 0.02, 0.045);  // matches the clear colour

void main() {
    vec3 n = normalize(v_nrm);
    vec3 l = normalize(u.light.xyz);
    vec3 v = normalize(u.eye.xyz - v_pos);
    float diff = max(dot(n, l), 0.0);
    float spec = pow(max(dot(n, normalize(l + v)), 0.0), 48.0);
    float rim = pow(1.0 - max(dot(n, v), 0.0), 3.0);
    vec3 c = v_col * (0.12 + 0.88 * diff) + vec3(0.9) * spec * 0.6 + v_col * rim * 0.35;
    float fog = 1.0 - exp(-pow(length(u.eye.xyz - v_pos) * 0.018, 2.0));
    out_col = vec4(mix(c, FOG, fog), 1.0);
}
